// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Services: commands this guest keeps running (`ProcessService.PutService`).
//!
//! Each service is a managed process (tag `svc:<name>`) watched by a
//! supervisor task: when it ends it is started again by its restart policy
//! after a backoff that doubles on quick failures; a health probe that fails
//! `failure_threshold` times in a row ends it, so the policy restarts it.
//! Definitions are kept in `<data_dir>/services/<name>.json`, so cua-spacesd
//! starts them again when it starts (after the guest boots) unless
//! `start_on_boot` is false or a caller stopped them. Output goes to
//! `<data_dir>/services/<name>.log`, rotated at `log_max_bytes` with one
//! older file (`<name>.log.1`) kept.
//!
//! Definitions hold environment variables and logs hold output, either of
//! which may contain secrets: the folder is `0700` and its files `0600`.
//! Put, control and delete run one at a time per service, so a service never
//! has two supervisors.

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use cua_proto::env::v1::{
    HealthProbe, ProcessConfig, ProcessEnd, RestartPolicy, ServiceAction, ServiceSpec,
    ServiceState, ServiceStatus, StartProcessRequest,
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt as _;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::{spawn, ProcessManager, Started};
use crate::util::{duration, timestamp};

/// Tag prefix of a service's processes.
pub const TAG_PREFIX: &str = "svc:";
/// Capability feature.
pub const FEATURE: &str = "process.services";

const DEFAULT_BACKOFF_MIN: Duration = Duration::from_secs(1);
const DEFAULT_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Longest wait between runs. Also keeps the next start a time that exists.
const LONGEST_BACKOFF: Duration = Duration::from_secs(24 * 60 * 60);
/// A run this long resets the backoff.
const STABLE_AFTER: Duration = Duration::from_secs(60);
const DEFAULT_PROBE_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_PROBE_GRACE: Duration = Duration::from_secs(10);
const DEFAULT_FAILURE_THRESHOLD: u32 = 3;
const DEFAULT_LOG_MAX: u64 = 10 * 1024 * 1024;
const DEFAULT_TAIL: u64 = 64 * 1024;
const MAX_TAIL: u64 = 4 * 1024 * 1024;
/// How long a stopped process gets after SIGTERM before SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long to wait for the end after SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// Most services one guest keeps.
pub const MAX_SERVICES: usize = 64;

/// What is kept on disk for one service.
#[derive(Serialize, Deserialize)]
struct Record {
    /// The spec, as protobuf JSON-free bytes (prost) in base64.
    spec: String,
    /// A caller stopped it: not started on boot until started again.
    #[serde(default)]
    stopped: bool,
}

/// Live state of one service.
struct Unit {
    spec: ServiceSpec,
    state: Mutex<Live>,
    stop: CancellationToken,
    /// The task that keeps it running. None: never started.
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl Unit {
    fn new(spec: ServiceSpec) -> Arc<Self> {
        Arc::new(Self {
            spec,
            state: Mutex::new(Live::default()),
            stop: CancellationToken::new(),
            supervisor: Mutex::new(None),
        })
    }

    /// Whether no supervisor can start another run or write to the log.
    fn supervisor_done(&self) -> bool {
        self.supervisor
            .lock()
            .expect("supervisor")
            .as_ref()
            .is_none_or(|t| t.is_finished())
    }
}

#[derive(Clone)]
struct Live {
    state: ServiceState,
    pid: u32,
    restarts: u32,
    started_at: Option<SystemTime>,
    last_end: Option<ProcessEnd>,
    probe_error: String,
    next_start_at: Option<SystemTime>,
}

impl Default for Live {
    fn default() -> Self {
        Self {
            state: ServiceState::Starting,
            pid: 0,
            restarts: 0,
            started_at: None,
            last_end: None,
            probe_error: String::new(),
            next_start_at: None,
        }
    }
}

/// The wait between a service's runs: it doubles from `min` up to `max`.
struct Backoff {
    min: Duration,
    max: Duration,
    /// The next wait.
    next: Duration,
}

impl Backoff {
    fn new(min: Duration, max: Duration) -> Self {
        Self {
            min,
            max,
            next: min,
        }
    }

    /// The wait after a run that lasted `ran`: `min` again after a stable one.
    fn after(&mut self, ran: Duration) -> Duration {
        if ran >= STABLE_AFTER {
            self.next = self.min;
        }
        let wait = self.next;
        self.next = (wait * 2).min(self.max);
        wait
    }
}

/// The guest's services.
pub struct ServiceManager {
    processes: Arc<ProcessManager>,
    dir: PathBuf,
    units: Mutex<BTreeMap<String, Arc<Unit>>>,
    /// One lock per service name with an operation running or waiting.
    locks: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// The right to change one service. Dropping the last one for a name also
/// drops the name's lock from the map.
struct NameLease {
    manager: Arc<ServiceManager>,
    name: String,
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl NameLease {
    async fn acquire(manager: Arc<ServiceManager>, name: &str) -> Self {
        let lock = manager
            .locks
            .lock()
            .expect("locks")
            .entry(name.to_owned())
            .or_default()
            .clone();
        // Built before the wait, so a cancelled waiter cleans up too.
        let mut lease = Self {
            manager,
            name: name.to_owned(),
            lock: Some(lock.clone()),
            guard: None,
        };
        lease.guard = Some(lock.lock_owned().await);
        lease
    }
}

impl Drop for NameLease {
    fn drop(&mut self) {
        self.guard = None;
        let mut locks = self.manager.locks.lock().expect("locks");
        self.lock = None;
        // Everyone else takes their first clone under `locks`, so a count of
        // one means only the map still holds it.
        if locks
            .get(&self.name)
            .is_some_and(|l| Arc::strong_count(l) == 1)
        {
            locks.remove(&self.name);
        }
    }
}

/// Runs a service change to its end even when the caller goes away: a
/// dropped request must not leave a service half stopped.
async fn complete<T: Send + 'static>(
    op: impl Future<Output = Result<T, Status>> + Send + 'static,
) -> Result<T, Status> {
    tokio::spawn(op)
        .await
        .unwrap_or_else(|e| Err(crate::error::internal(format!("service change: {e}"))))
}

/// Checks a service name.
pub fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.')
        })
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn unb64(s: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

fn invalid(m: impl Into<String>) -> Status {
    crate::error::invalid(m.into())
}

/// Takes away every permission of `file` beyond `mode`.
#[cfg(unix)]
fn tighten(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if file.metadata()?.permissions().mode() & 0o777 & !mode != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten(_file: &File, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Makes an existing folder private to this user. Refuses a symlink.
#[cfg(unix)]
fn tighten_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    tighten(&dir, 0o700)
}

#[cfg(not(unix))]
fn tighten_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Creates `dir` private to this user, or tightens it when it exists.
fn private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    tighten_dir(dir)
}

/// Opens a regular file (`0600` when this creates it). Refuses a symlink,
/// and never blocks on a FIFO.
fn open_private(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

fn read_private(path: &Path) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    open_private(OpenOptions::new().read(true), path)?.read_to_end(&mut data)?;
    Ok(data)
}

/// The last `max` bytes of a file, and whether it holds more. Reads no more
/// than that: a log may be as large as its owner allowed.
fn read_private_tail(path: &Path, max: u64) -> io::Result<(Vec<u8>, bool)> {
    let mut file = open_private(OpenOptions::new().read(true), path)?;
    let skipped = file.metadata()?.len().saturating_sub(max);
    file.seek(io::SeekFrom::Start(skipped))?;
    let mut data = Vec::new();
    file.take(max).read_to_end(&mut data)?;
    Ok((data, skipped > 0))
}

/// Replaces `path` with a `0600` file holding `bytes`, durably: a crash
/// leaves the old file or the new one.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let written = open_private(OpenOptions::new().write(true).create_new(true), &tmp)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return written;
    }
    // The new file is already in place, so this cannot fail the write.
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        if let Err(e) = File::open(dir).and_then(|d| d.sync_all()) {
            tracing::warn!(path = %dir.display(), "sync services dir: {e}");
        }
    }
    Ok(())
}

fn not_found(name: &str) -> Status {
    crate::error::status(
        tonic::Code::NotFound,
        cua_proto::env::v1::ErrorReason::Unspecified,
        format!("no service {name:?}"),
    )
}

impl ServiceManager {
    /// Opens `<data_dir>/services` and starts every service that starts on
    /// boot and was not stopped.
    pub fn start(processes: Arc<ProcessManager>, data_dir: &Path) -> Arc<Self> {
        let dir = data_dir.join("services");
        let manager = Arc::new(Self {
            processes,
            dir,
            units: Mutex::new(BTreeMap::new()),
            locks: Mutex::new(BTreeMap::new()),
        });
        for (spec, stopped) in manager.load() {
            let on_boot = spec.start_on_boot.unwrap_or(true);
            let unit = manager.insert(spec);
            if on_boot && !stopped {
                manager.spawn_supervisor(unit);
            } else {
                unit.state.lock().expect("unit").state = ServiceState::Stopped;
            }
        }
        manager
    }

    /// Reads the saved services. Tightens the folder and its files first:
    /// earlier versions wrote them readable by every user.
    fn load(&self) -> Vec<(ServiceSpec, bool)> {
        match std::fs::symlink_metadata(&self.dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                tracing::error!(path = %self.dir.display(), "services dir is not a directory; no service is loaded");
                return Vec::new();
            }
            Err(_) => return Vec::new(),
        }
        if let Err(e) = tighten_dir(&self.dir) {
            tracing::warn!(path = %self.dir.display(), "could not make the services dir private: {e}");
        }
        let Ok(read) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for e in read.flatten() {
            let p = e.path();
            let file_name = e.file_name();
            let file_name = file_name.to_string_lossy();
            if file_name.ends_with(".json.tmp") {
                // Left by a crash during a save.
                let _ = std::fs::remove_file(&p);
                continue;
            }
            let is_record = file_name.ends_with(".json");
            if !is_record && !file_name.ends_with(".log") && !file_name.ends_with(".log.1") {
                continue;
            }
            if let Err(e) =
                open_private(OpenOptions::new().read(true), &p).and_then(|f| tighten(&f, 0o600))
            {
                tracing::warn!(path = %p.display(), "could not make a service file private: {e}");
            }
            if !is_record {
                continue;
            }
            let Some(record) = read_private(&p)
                .ok()
                .and_then(|b| serde_json::from_slice::<Record>(&b).ok())
            else {
                tracing::warn!(path = %p.display(), "unreadable service record");
                continue;
            };
            let Some(spec) = unb64(&record.spec)
                .and_then(|b| <ServiceSpec as prost::Message>::decode(b.as_slice()).ok())
            else {
                continue;
            };
            if valid_name(&spec.name) {
                out.push((spec, record.stopped));
            }
        }
        out
    }

    fn save(&self, spec: &ServiceSpec, stopped: bool) -> Result<(), Status> {
        let failed = |e: io::Error| crate::error::internal(format!("save service: {e}"));
        private_dir(&self.dir).map_err(failed)?;
        let record = Record {
            spec: b64(&prost::Message::encode_to_vec(spec)),
            stopped,
        };
        let bytes = serde_json::to_vec(&record).map_err(|e| failed(e.into()))?;
        write_private(&self.dir.join(format!("{}.json", spec.name)), &bytes).map_err(failed)
    }

    fn log_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.log"))
    }

    fn insert(&self, spec: ServiceSpec) -> Arc<Unit> {
        let name = spec.name.clone();
        let unit = Unit::new(spec);
        self.units.lock().expect("units").insert(name, unit.clone());
        unit
    }

    fn unit(&self, name: &str) -> Result<Arc<Unit>, Status> {
        self.units
            .lock()
            .expect("units")
            .get(name)
            .cloned()
            .ok_or_else(|| not_found(name))
    }

    fn status_of(&self, unit: &Unit) -> ServiceStatus {
        let live = unit.state.lock().expect("unit").clone();
        ServiceStatus {
            spec: Some(unit.spec.clone()),
            state: live.state as i32,
            pid: live.pid,
            restarts: live.restarts,
            started_at: live.started_at.map(timestamp),
            last_end: live.last_end,
            probe_error: live.probe_error,
            next_start_at: live.next_start_at.map(timestamp),
            log_path: self.log_path(&unit.spec.name).display().to_string(),
        }
    }

    /// Checks a spec and fills its defaults.
    fn check(spec: &ServiceSpec) -> Result<(), Status> {
        if !valid_name(&spec.name) {
            return Err(invalid(format!(
                "service name {:?}: use 1 to 63 lowercase letters, digits, '-', '_' or '.', \
                 starting with a letter or digit",
                spec.name
            )));
        }
        spec.config
            .as_ref()
            .filter(|c| !c.command.trim().is_empty())
            .ok_or_else(|| invalid("a service needs a command"))?;
        if let Some(p) = &spec.probe {
            let set = [p.exec.is_some(), !p.http.is_empty(), !p.tcp.is_empty()]
                .iter()
                .filter(|s| **s)
                .count();
            if set != 1 {
                return Err(invalid(
                    "a health probe checks one thing: set exactly one of exec, http or tcp",
                ));
            }
            if !p.http.is_empty()
                && !p.http.starts_with("http://")
                && !p.http.starts_with("https://")
            {
                return Err(invalid("probe http must be an http(s):// URL"));
            }
            if !p.http.is_empty() {
                reqwest::Url::parse(&p.http).map_err(|e| invalid(format!("probe http: {e}")))?;
            }
        }
        Ok(())
    }

    /// `PutService`.
    pub async fn put(self: &Arc<Self>, spec: ServiceSpec) -> Result<ServiceStatus, Status> {
        Self::check(&spec)?;
        let manager = self.clone();
        complete(async move {
            let _lease = NameLease::acquire(manager.clone(), &spec.name).await;
            manager.put_leased(spec).await
        })
        .await
    }

    async fn put_leased(self: Arc<Self>, spec: ServiceSpec) -> Result<ServiceStatus, Status> {
        let replaced = self.units.lock().expect("units").get(&spec.name).cloned();
        let unit = if let Some(old) = replaced {
            // Saved first: when that fails, the old service keeps running.
            self.save(&spec, false)?;
            self.halt(&old).await;
            self.insert(spec)
        } else {
            let unit = Unit::new(spec);
            let name = &unit.spec.name;
            {
                // Checked and taken in one step, so concurrent puts of new
                // names cannot pass the limit together.
                let mut units = self.units.lock().expect("units");
                if units.len() >= MAX_SERVICES {
                    return Err(crate::error::status(
                        tonic::Code::ResourceExhausted,
                        cua_proto::env::v1::ErrorReason::Unspecified,
                        format!("at most {MAX_SERVICES} services"),
                    ));
                }
                units.insert(name.clone(), unit.clone());
            }
            if let Err(e) = self.save(&unit.spec, false) {
                self.units.lock().expect("units").remove(name);
                return Err(e);
            }
            unit
        };
        self.spawn_supervisor(unit.clone());
        Ok(self.status_of(&unit))
    }

    /// `DeleteService`.
    pub async fn delete(self: &Arc<Self>, name: &str) -> Result<(), Status> {
        let (manager, name) = (self.clone(), name.to_owned());
        complete(async move {
            let _lease = NameLease::acquire(manager.clone(), &name).await;
            let unit = manager.unit(&name)?;
            // First: when the definition stays, the next start of the driver
            // runs the service again, so it is not deleted.
            match std::fs::remove_file(manager.dir.join(format!("{name}.json"))) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(crate::error::internal(format!("delete service: {e}")));
                }
                _ => {}
            }
            manager.halt(&unit).await;
            manager.units.lock().expect("units").remove(&name);
            let _ = std::fs::remove_file(manager.log_path(&name));
            let _ = std::fs::remove_file(manager.dir.join(format!("{name}.log.1")));
            Ok(())
        })
        .await
    }

    /// `ListServices`.
    pub fn list(&self) -> Vec<ServiceStatus> {
        let units: Vec<Arc<Unit>> = self
            .units
            .lock()
            .expect("units")
            .values()
            .cloned()
            .collect();
        units.iter().map(|u| self.status_of(u)).collect()
    }

    /// `ControlService`.
    pub async fn control(
        self: &Arc<Self>,
        name: &str,
        action: ServiceAction,
    ) -> Result<ServiceStatus, Status> {
        let (manager, name) = (self.clone(), name.to_owned());
        complete(async move {
            let _lease = NameLease::acquire(manager.clone(), &name).await;
            manager.control_leased(&name, action).await
        })
        .await
    }

    async fn control_leased(
        self: Arc<Self>,
        name: &str,
        action: ServiceAction,
    ) -> Result<ServiceStatus, Status> {
        let unit = self.unit(name)?;
        match action {
            ServiceAction::Unspecified => Err(invalid("action is required")),
            ServiceAction::Stop => {
                self.halt(&unit).await;
                {
                    // It is stopped now, whether or not that can be saved.
                    let mut live = unit.state.lock().expect("unit");
                    live.state = ServiceState::Stopped;
                    live.next_start_at = None;
                }
                self.save(&unit.spec, true)?;
                Ok(self.status_of(&unit))
            }
            ServiceAction::Start | ServiceAction::Restart => {
                let running = matches!(
                    unit.state.lock().expect("unit").state,
                    ServiceState::Starting
                        | ServiceState::Running
                        | ServiceState::Unhealthy
                        | ServiceState::Backoff
                ) && !unit.stop.is_cancelled();
                if running && action == ServiceAction::Start {
                    return Ok(self.status_of(&unit));
                }
                self.save(&unit.spec, false)?;
                self.halt(&unit).await;
                let restarts = unit.state.lock().expect("unit").restarts;
                let fresh = self.insert(unit.spec.clone());
                fresh.state.lock().expect("unit").restarts = restarts;
                self.spawn_supervisor(fresh.clone());
                Ok(self.status_of(&fresh))
            }
        }
    }

    /// `GetServiceLogs`: the last `tail` bytes of the log (and of the older
    /// file when the current one is shorter).
    pub fn logs(&self, name: &str, tail: u64) -> Result<(Vec<u8>, bool), Status> {
        self.unit(name)?;
        let tail = match tail {
            0 => DEFAULT_TAIL,
            n => n.min(MAX_TAIL),
        };
        let (current, mut truncated) =
            read_private_tail(&self.log_path(name), tail).unwrap_or_default();
        let need = tail - current.len() as u64;
        let older = self.dir.join(format!("{name}.log.1"));
        let (mut data, older_truncated) = read_private_tail(&older, need).unwrap_or_default();
        truncated |= older_truncated;
        data.extend_from_slice(&current);
        Ok((data, truncated))
    }

    /// Stops every service without changing what starts on the next boot.
    /// The server calls this before exiting so a restarted daemon does not
    /// overlap the previous service processes.
    pub async fn shutdown(&self) {
        let units: Vec<Arc<Unit>> = self
            .units
            .lock()
            .expect("units")
            .values()
            .cloned()
            .collect();
        futures_util::future::join_all(units.iter().map(|unit| self.halt(unit))).await;
    }

    /// Stops a unit's process (SIGTERM to its group, then SIGKILL after the
    /// grace) and waits until its supervisor has ended, so nothing of the
    /// unit can start a process or write a log line afterwards.
    async fn halt(&self, unit: &Unit) {
        unit.stop.cancel();
        let tag = format!("{TAG_PREFIX}{}", unit.spec.name);
        let deadline = Instant::now() + STOP_GRACE + KILL_GRACE;
        let mut signalled = HashSet::new();
        // Tasks of their own: a caller that goes away does not stop them.
        let mut ending = Vec::new();
        while Instant::now() < deadline {
            // Read before the processes: a supervisor that has ended
            // cannot add one after the list is taken.
            let done = unit.supervisor_done();
            let running = self.processes.running_with_tag(&tag);
            if done && running.is_empty() {
                // The run is over, but not yet what it left in its group.
                for task in ending {
                    let _ = task.await;
                }
                return;
            }
            // Listed each time: the supervisor may have been starting a
            // run when it was told to stop.
            for p in running {
                if signalled.insert(p.pid()) {
                    ending.push(tokio::spawn(super::terminate(p, STOP_GRACE)));
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tracing::warn!(service = %unit.spec.name, "still ending after SIGKILL");
    }

    fn spawn_supervisor(self: &Arc<Self>, unit: Arc<Unit>) {
        let task = tokio::spawn(self.clone().supervise(unit.clone()));
        *unit.supervisor.lock().expect("supervisor") = Some(task);
    }

    async fn supervise(self: Arc<Self>, unit: Arc<Unit>) {
        let spec = unit.spec.clone();
        let policy = RestartPolicy::try_from(spec.restart).unwrap_or(RestartPolicy::Always);
        let min = duration(spec.backoff_min.as_ref())
            .filter(|d| !d.is_zero())
            .unwrap_or(DEFAULT_BACKOFF_MIN)
            .min(LONGEST_BACKOFF);
        let max = duration(spec.backoff_max.as_ref())
            .filter(|d| !d.is_zero())
            .unwrap_or(DEFAULT_BACKOFF_MAX)
            .clamp(min, LONGEST_BACKOFF);
        let mut backoff = Backoff::new(min, max);
        let mut first = true;
        loop {
            if unit.stop.is_cancelled() {
                return;
            }
            if !first {
                unit.state.lock().expect("unit").restarts += 1;
            }
            first = false;
            let request = StartProcessRequest {
                config: spec.config.clone().map(|mut c| {
                    c.timeout = None;
                    c
                }),
                tag: format!("{TAG_PREFIX}{}", spec.name),
                ..Default::default()
            };
            let started = self.processes.start_off_worker(request, |s| s).await;
            let entry = match started {
                Ok(Started::New(e)) => e,
                Ok(Started::Failed(end)) => {
                    {
                        let mut live = unit.state.lock().expect("unit");
                        live.state = ServiceState::Failed;
                        live.last_end = Some(end.clone());
                    }
                    self.append_log(
                        &spec,
                        format!("[cua] could not start: {}\n", end.error).as_bytes(),
                    );
                    if !self
                        .wait_backoff(&unit, policy, &end, &mut backoff, Duration::ZERO)
                        .await
                    {
                        return;
                    }
                    continue;
                }
                Ok(_) => return,
                Err(status) => {
                    {
                        let mut live = unit.state.lock().expect("unit");
                        live.state = ServiceState::Failed;
                        live.probe_error = status.message().to_owned();
                    }
                    return;
                }
            };
            let started = Instant::now();
            {
                let mut live = unit.state.lock().expect("unit");
                live.state = if spec.probe.is_some() {
                    ServiceState::Starting
                } else {
                    ServiceState::Running
                };
                live.pid = entry.pid();
                live.started_at = Some(SystemTime::now());
                live.next_start_at = None;
                live.probe_error.clear();
            }
            let logs = {
                let (manager, entry, spec) = (self.clone(), entry.clone(), spec.clone());
                tokio::spawn(async move { manager.pump_logs(&spec, &entry).await })
            };
            let mut probe = spec.probe.clone().map(|p| {
                let (manager, unit) = (self.clone(), unit.clone());
                tokio::spawn(async move { probe_loop(&manager.processes, &unit, p).await })
            });
            let gave_up = async {
                match probe.as_mut() {
                    Some(p) => p.await.is_ok(),
                    None => std::future::pending().await,
                }
            };
            let end = tokio::select! {
                end = entry.ended() => Some(end),
                _ = unit.stop.cancelled() => None,
                true = gave_up => {
                    // All of it, before the next run needs its ports.
                    super::terminate(entry.clone(), STOP_GRACE).await;
                    Some(entry.ended().await)
                }
            };
            if let Some(p) = probe.filter(|p| !p.is_finished()) {
                p.abort();
                // It may be mid-write to the state on another thread.
                let _ = p.await;
            }
            let Some(end) = end else {
                // Stopped by a caller: `halt` ends the process.
                let ended = tokio::time::timeout(Duration::from_secs(20), entry.ended()).await;
                if let Ok(end) = ended {
                    let mut live = unit.state.lock().expect("unit");
                    live.pid = 0;
                    live.last_end = Some(end);
                }
                let _ = logs.await;
                return;
            };
            let _ = logs.await;
            {
                let mut live = unit.state.lock().expect("unit");
                live.pid = 0;
                live.last_end = Some(end.clone());
            }
            self.append_log(&spec, describe_end(&end).as_bytes());
            if !self
                .wait_backoff(&unit, policy, &end, &mut backoff, started.elapsed())
                .await
            {
                return;
            }
        }
    }

    /// After a run: whether to start again (after the backoff wait).
    async fn wait_backoff(
        &self,
        unit: &Unit,
        policy: RestartPolicy,
        end: &ProcessEnd,
        backoff: &mut Backoff,
        ran: Duration,
    ) -> bool {
        let failed = end.exit_code != Some(0) || end.signal != 0 || !end.error.is_empty();
        let again = match policy {
            RestartPolicy::Always | RestartPolicy::Unspecified => true,
            RestartPolicy::OnFailure => failed,
            RestartPolicy::Never => false,
        };
        if !again || unit.stop.is_cancelled() {
            let mut live = unit.state.lock().expect("unit");
            if live.state != ServiceState::Failed {
                live.state = ServiceState::Exited;
            }
            return false;
        }
        let wait = backoff.after(ran);
        {
            let mut live = unit.state.lock().expect("unit");
            live.state = ServiceState::Backoff;
            live.next_start_at = Some(SystemTime::now() + wait);
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => !unit.stop.is_cancelled(),
            _ = unit.stop.cancelled() => false,
        }
    }

    /// Copies a run's output into the log file as it arrives.
    async fn pump_logs(&self, spec: &ServiceSpec, entry: &super::ProcessEntry) {
        let output = entry.output().clone();
        let mut progress = output.subscribe();
        let mut next = output.bounds().0;
        loop {
            let batch = output.read_from(next, 256 * 1024);
            if batch.next < next {
                next = batch.next;
            }
            for c in &batch.chunks {
                self.append_log(spec, &c.data);
            }
            let advanced = batch.next != next;
            next = batch.next;
            if advanced {
                continue;
            }
            if progress.borrow().closed && next >= output.bounds().1 {
                return;
            }
            if progress.changed().await.is_err() {
                return;
            }
        }
    }

    fn append_log(&self, spec: &ServiceSpec, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let max = match spec.log_max_bytes {
            0 => DEFAULT_LOG_MAX,
            n => n,
        };
        let path = self.log_path(&spec.name);
        let len = std::fs::symlink_metadata(&path).map_or(0, |m| m.len());
        if len + data.len() as u64 > max {
            let _ = std::fs::rename(&path, self.dir.join(format!("{}.log.1", spec.name)));
        }
        let open = || open_private(OpenOptions::new().create(true).append(true), &path);
        let file = open().or_else(|e| match e.kind() {
            io::ErrorKind::NotFound => private_dir(&self.dir).and_then(|()| open()),
            _ => Err(e),
        });
        if let Ok(mut f) = file {
            let _ = f.write_all(data);
        }
    }
}

fn describe_end(end: &ProcessEnd) -> String {
    if !end.error.is_empty() {
        format!("[cua] ended: {}\n", end.error)
    } else if let Some(code) = end.exit_code {
        format!("[cua] exited with code {code}\n")
    } else {
        format!("[cua] ended by signal {}\n", end.signal_number)
    }
}

/// Checks a run's health; returns after `threshold` failures in a row, when
/// the run is to be ended (the policy then restarts it).
async fn probe_loop(processes: &ProcessManager, unit: &Unit, probe: HealthProbe) {
    let interval = duration(probe.interval.as_ref())
        .filter(|d| !d.is_zero())
        .unwrap_or(DEFAULT_PROBE_INTERVAL);
    let timeout = duration(probe.timeout.as_ref())
        .filter(|d| !d.is_zero())
        .unwrap_or(DEFAULT_PROBE_TIMEOUT);
    let grace = duration(probe.start_period.as_ref()).unwrap_or(DEFAULT_PROBE_GRACE);
    let threshold = match probe.failure_threshold {
        0 => DEFAULT_FAILURE_THRESHOLD,
        n => n,
    };
    let started = Instant::now();
    let mut failures = 0u32;
    let mut client = None;
    loop {
        tokio::time::sleep(interval.min(Duration::from_secs(3600))).await;
        // Outside the check's timeout: reading the system's certificates can
        // take longer than a short one.
        if client.is_none() && !probe.http.is_empty() {
            client = probe_client(&probe.http).await;
        }
        let result = tokio::time::timeout(timeout, check(processes, &probe, client.as_ref()))
            .await
            .unwrap_or_else(|_| Err(format!("no answer within {}s", timeout.as_secs_f32())));
        if result.is_err() {
            // Read the certificates again next time: a service may install
            // its own CA while it starts.
            client = None;
        }
        let give_up = {
            let mut live = unit.state.lock().expect("unit");
            match result {
                Ok(()) => {
                    failures = 0;
                    live.probe_error.clear();
                    live.state = ServiceState::Running;
                    false
                }
                Err(e) => {
                    live.probe_error = e;
                    if started.elapsed() >= grace {
                        failures += 1;
                        live.state = ServiceState::Unhealthy;
                    }
                    failures >= threshold
                }
            }
        };
        if give_up {
            tracing::warn!(service = %unit.spec.name, "health check failed {threshold} times; restarting");
            return;
        }
    }
}

/// One health check.
async fn check(
    processes: &ProcessManager,
    probe: &HealthProbe,
    client: Option<&reqwest::Client>,
) -> Result<(), String> {
    if let Some(cmd) = &probe.exec {
        return exec_probe(processes, cmd).await;
    }
    if !probe.tcp.is_empty() {
        return tokio::net::TcpStream::connect(probe.tcp.as_str())
            .await
            .map(|_| ())
            .map_err(|e| format!("tcp {}: {e}", probe.tcp));
    }
    let client = client.ok_or("could not set up an HTTP client")?;
    http_probe(client, &probe.http).await
}

/// Bytes of a check's stderr looked at for its last line.
const PROBE_STDERR_TAIL: usize = 4 * 1024;

/// A running check. Dropped before it ended (it took too long, or the run it
/// checks is over), it is killed with everything it started.
struct ProbeChild(spawn::ChildProc);

impl Drop for ProbeChild {
    fn drop(&mut self) {
        // The id is there only until the child is reaped, so it cannot be
        // another process's by now. The check leads its own group.
        #[cfg(unix)]
        if let Some(pid) = self.0.id().and_then(|id| i32::try_from(id).ok()) {
            if pid > 1 {
                // SAFETY: kill(2) takes no pointers.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
        }
        #[cfg(not(unix))]
        let _ = self.0.start_kill();
    }
}

/// Runs a check like the service itself: the same user, environment (never
/// this process's own secrets) and default directory.
async fn exec_probe(processes: &ProcessManager, cmd: &ProcessConfig) -> Result<(), String> {
    let request = StartProcessRequest {
        config: Some(cmd.clone()),
        ..Default::default()
    };
    let spec = processes
        .resolve_spec(&request)
        .map_err(|e| e.message().to_owned())?;
    let failed = |e: io::Error| format!("{}: {e}", cmd.command);
    // Off the workers, like the start of a service. In its guard at once: the
    // check may be over by the time it has started.
    let started = tokio::task::spawn_blocking(move || {
        spawn::spawn_pipes(&spec).map(|s| (ProbeChild(s.child), s.stdout, s.stderr))
    });
    let (mut child, child_stdout, child_stderr) = started
        .await
        .unwrap_or_else(|e| Err(io::Error::other(e)))
        .map_err(failed)?;
    // Read while it runs, or a full pipe would stop it.
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let status = {
        let output = async {
            tokio::join!(
                read_last(child_stdout, 0, &mut stdout),
                read_last(child_stderr, PROBE_STDERR_TAIL, &mut stderr),
            )
        };
        tokio::pin!(output);
        tokio::select! {
            status = child.0.wait() => {
                // What is left in the pipe, which something it started may
                // hold open.
                let _ = tokio::time::timeout(Duration::from_millis(200), &mut output).await;
                status
            }
            _ = &mut output => child.0.wait().await,
        }
    }
    .map_err(failed)?;
    if status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&stderr);
    let last = stderr.lines().last().map(|l| format!(": {l}"));
    Err(format!("exited with {status}{}", last.unwrap_or_default()))
}

/// Reads to the end, keeping the last `keep` bytes in `tail`.
async fn read_last(
    reader: Option<Box<dyn tokio::io::AsyncRead + Send + Unpin>>,
    keep: usize,
    tail: &mut Vec<u8>,
) {
    let Some(mut reader) = reader else { return };
    let mut buf = vec![0u8; 16 * 1024];
    while let Ok(n @ 1..) = reader.read(&mut buf).await {
        tail.extend_from_slice(&buf[..n]);
        tail.drain(..tail.len().saturating_sub(keep));
    }
}

/// A client for checks of `url`. `https://` is verified against the public
/// roots and the system's own (which has a guest's private CA).
async fn probe_client(url: &str) -> Option<reqwest::Client> {
    let builder = probe_client_builder(url);
    // Reads the system's certificates.
    tokio::task::spawn_blocking(move || builder.build())
        .await
        .ok()?
        .inspect_err(|e| tracing::warn!("health check client: {e}"))
        .ok()
}

fn probe_client_builder(url: &str) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .tls_built_in_root_certs(url.starts_with("https://"))
        // The service itself is checked: not a proxy, not a kept connection,
        // not the target of its redirect.
        .no_proxy()
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::none())
}

async fn http_probe(client: &reqwest::Client, url: &str) -> Result<(), String> {
    let resp = client.get(url).send().await.map_err(|e| {
        // reqwest's own message leaves out the cause (a bad certificate).
        let e = e.without_url();
        let mut message = format!("{url}: {e}");
        let mut cause = std::error::Error::source(&e);
        while let Some(c) = cause {
            message.push_str(&format!(": {c}"));
            cause = c.source();
        }
        message
    })?;
    let code = resp.status();
    if code.is_success() || code.is_redirection() {
        Ok(())
    } else {
        Err(format!("{url}: {code}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_checked() {
        for ok in ["web", "a", "api-2", "db_main", "x.y"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "-a", "Web", "a b", "a/b", &"a".repeat(64)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_probe_checks_one_thing() {
        let mut spec = ServiceSpec {
            name: "web".into(),
            config: Some(ProcessConfig {
                command: "true".into(),
                ..Default::default()
            }),
            probe: Some(HealthProbe {
                tcp: "127.0.0.1:1".into(),
                http: "http://127.0.0.1:1/".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(ServiceManager::check(&spec).is_err());
        spec.probe.as_mut().unwrap().http.clear();
        assert!(ServiceManager::check(&spec).is_ok());
        spec.config = None;
        assert!(ServiceManager::check(&spec).is_err());
    }

    #[test]
    fn a_probe_url_must_parse() {
        let mut spec = sleeper("web");
        for (url, ok) in [
            ("https://127.0.0.1:8443/health", true),
            ("http://localhost:80", true),
            ("https://", false),
            ("https://localhost:99999/", false),
            ("ftp://localhost/", false),
        ] {
            spec.probe = Some(HealthProbe {
                http: url.into(),
                ..Default::default()
            });
            assert_eq!(ServiceManager::check(&spec).is_ok(), ok, "{url}");
        }
    }

    #[test]
    fn a_stable_run_resets_the_backoff_to_the_configured_minimum() {
        let secs = Duration::from_secs;
        let mut backoff = Backoff::new(secs(30), secs(100));
        let waits: Vec<_> = (0..3).map(|_| backoff.after(secs(1))).collect();
        assert_eq!(waits, [secs(30), secs(60), secs(100)]);
        assert_eq!(backoff.after(STABLE_AFTER), secs(30));
        assert_eq!(backoff.after(secs(1)), secs(60));
    }

    fn sleeper(name: &str) -> ServiceSpec {
        shell(name, "sleep 600")
    }

    /// A service running `script`, restarted almost at once when it ends.
    fn shell(name: &str, script: &str) -> ServiceSpec {
        let backoff = Some(crate::util::proto_duration(Duration::from_millis(20)));
        ServiceSpec {
            name: name.into(),
            config: Some(ProcessConfig {
                command: "sh".into(),
                args: vec!["-c".into(), script.into()],
                ..Default::default()
            }),
            backoff_min: backoff,
            backoff_max: backoff,
            ..Default::default()
        }
    }

    #[cfg(unix)]
    mod running {
        use super::super::super::testing;
        use super::*;
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        fn start(data_dir: &Path) -> Arc<ServiceManager> {
            let ctx = crate::context::ServerContext::new(
                crate::config::ServerConfig {
                    data_dir: data_dir.to_owned(),
                    ..Default::default()
                },
                None,
            );
            ServiceManager::start(ProcessManager::new(ctx), data_dir)
        }

        fn mode(path: &Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        fn write_mode(path: &Path, data: &[u8], mode: u32) {
            std::fs::write(path, data).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        async fn eventually(what: &str, check: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !check() {
                assert!(Instant::now() < deadline, "never: {what}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        fn processes(m: &ServiceManager, name: &str) -> usize {
            m.processes
                .running_with_tag(&format!("{TAG_PREFIX}{name}"))
                .len()
        }

        #[tokio::test]
        async fn a_stopped_service_leaves_no_member_that_ignores_sigterm() {
            let data = tempfile::tempdir().unwrap();
            let beat = data.path().join("beat");
            let m = start(data.path());
            m.put(shell("web", &testing::stubborn(&beat)))
                .await
                .unwrap();
            eventually("a beat", || testing::beats(&beat) > 0).await;
            m.control("web", ServiceAction::Stop).await.unwrap();
            testing::assert_silent(&beat).await;
        }

        #[tokio::test]
        async fn a_stopped_service_reports_no_process_and_how_it_ended() {
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            m.put(sleeper("web")).await.unwrap();
            eventually("a run", || live(&m).pid != 0).await;
            let status = m.control("web", ServiceAction::Stop).await.unwrap();
            assert_eq!(status.state, ServiceState::Stopped as i32);
            assert_eq!(status.pid, 0);
            assert!(status.last_end.is_some());
        }

        #[tokio::test]
        async fn shutdown_stops_services_without_marking_them_stopped() {
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            m.put(sleeper("web")).await.unwrap();
            eventually("a run", || live(&m).pid != 0).await;
            let first = live(&m).pid;
            m.shutdown().await;
            assert_eq!(processes(&m, "web"), 0);
            let record: Record = serde_json::from_slice(
                &std::fs::read(data.path().join("services").join("web.json")).unwrap(),
            )
            .unwrap();
            assert!(!record.stopped);
            let m2 = start(data.path());
            eventually("a new run after restart", || {
                let live = live(&m2);
                live.pid != 0 && live.pid != first
            })
            .await;
            assert_eq!(processes(&m2, "web"), 1);
            m2.shutdown().await;
            assert_eq!(processes(&m2, "web"), 0);
        }

        #[tokio::test]
        async fn a_service_stopped_between_runs_has_no_next_start() {
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            let mut spec = shell("web", "exit 1");
            spec.backoff_min = Some(crate::util::proto_duration(Duration::from_secs(600)));
            m.put(spec).await.unwrap();
            eventually("a backoff", || live(&m).next_start_at.is_some()).await;
            let status = m.control("web", ServiceAction::Stop).await.unwrap();
            assert_eq!(status.state, ServiceState::Stopped as i32);
            assert_eq!(status.next_start_at, None);
        }

        #[tokio::test]
        async fn an_unhealthy_run_is_gone_before_the_next_one_starts() {
            let data = tempfile::tempdir().unwrap();
            let (beat, runs) = (data.path().join("beat"), data.path().join("runs"));
            let m = start(data.path());
            // Only the first run has the stubborn member.
            let script = format!(
                "[ -e \"{0}\" ] && {{ echo again >> \"{0}\"; exec sleep 600; }}; echo first > \"{0}\"; {1}",
                runs.display(),
                testing::stubborn(&beat)
            );
            let mut spec = shell("web", &script);
            spec.probe = Some(HealthProbe {
                exec: Some(ProcessConfig {
                    command: "false".into(),
                    ..Default::default()
                }),
                interval: Some(crate::util::proto_duration(Duration::from_millis(500))),
                start_period: Some(Default::default()),
                failure_threshold: 1,
                ..Default::default()
            });
            m.put(spec).await.unwrap();
            eventually("a second run", || {
                std::fs::read_to_string(&runs).is_ok_and(|r| r.contains("again"))
            })
            .await;
            assert!(testing::beats(&beat) > 0, "the member never ran");
            testing::assert_silent(&beat).await;
            m.delete("web").await.unwrap();
        }

        #[tokio::test]
        async fn a_service_whose_definition_stays_is_not_deleted() {
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            m.put(sleeper("web")).await.unwrap();
            // Something that cannot be removed as a file.
            let record = data.path().join("services").join("web.json");
            std::fs::remove_file(&record).unwrap();
            std::fs::create_dir(&record).unwrap();
            assert!(m.delete("web").await.is_err());
            assert_eq!(m.list().len(), 1);
            std::fs::remove_dir(&record).unwrap();
            m.delete("web").await.unwrap();
            assert!(m.list().is_empty());
        }

        #[tokio::test]
        async fn definitions_and_logs_are_private() {
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            let mut spec = shell("web", "echo $API_KEY; sleep 600");
            spec.log_max_bytes = 8;
            let env = &mut spec.config.as_mut().unwrap().env;
            env.insert("API_KEY".into(), "secret".into());
            m.put(spec.clone()).await.unwrap();
            let dir = data.path().join("services");
            eventually("a log", || dir.join("web.log").exists()).await;
            // The second run's output rotates the first's.
            m.control("web", ServiceAction::Restart).await.unwrap();
            eventually("a rotated log", || dir.join("web.log.1").exists()).await;
            eventually("a new log", || dir.join("web.log").exists()).await;
            assert_eq!(mode(&dir), 0o700);
            for file in ["web.json", "web.log", "web.log.1"] {
                assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
            }
            assert!(!dir.join("web.json.tmp").exists());
            m.delete("web").await.unwrap();
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        }

        #[tokio::test]
        async fn startup_tightens_what_is_there_and_follows_no_symlink() {
            let data = tempfile::tempdir().unwrap();
            let dir = data.path().join("services");
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let record = |name: &str| {
                let mut spec = sleeper(name);
                spec.start_on_boot = Some(false);
                serde_json::to_vec(&Record {
                    spec: b64(&prost::Message::encode_to_vec(&spec)),
                    stopped: false,
                })
                .unwrap()
            };
            write_mode(&dir.join("web.json"), &record("web"), 0o644);
            write_mode(&dir.join("web.log"), b"new", 0o644);
            write_mode(&dir.join("web.log.1"), b"old", 0o666);
            write_mode(&dir.join("web.json.tmp"), b"partial", 0o644);
            let outside = data.path().join("outside.json");
            write_mode(&outside, &record("evil"), 0o644);
            symlink(&outside, dir.join("evil.json")).unwrap();
            symlink(&outside, dir.join("evil.log")).unwrap();

            let m = start(data.path());
            assert_eq!(mode(&dir), 0o700);
            for file in ["web.json", "web.log", "web.log.1"] {
                assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
            }
            assert!(!dir.join("web.json.tmp").exists());
            assert_eq!(mode(&outside), 0o644);
            let names: Vec<_> = m.list().into_iter().map(|s| s.spec.unwrap().name).collect();
            assert_eq!(names, ["web"]);
            assert_eq!(m.logs("web", 0).unwrap().0, b"oldnew");

            // A service's output does not go through a planted link, and a
            // save replaces the link instead of writing to its target.
            m.append_log(&sleeper("evil"), b"output");
            m.save(&sleeper("evil"), true).unwrap();
            assert_eq!(std::fs::read(&outside).unwrap(), record("evil"));
            assert!(std::fs::symlink_metadata(dir.join("evil.json"))
                .unwrap()
                .is_file());
        }

        #[tokio::test]
        async fn a_symlinked_services_dir_is_refused() {
            let data = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            std::fs::set_permissions(outside.path(), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            symlink(outside.path(), data.path().join("services")).unwrap();
            let m = start(data.path());
            assert!(m.put(sleeper("web")).await.is_err());
            assert!(m.list().is_empty());
            assert_eq!(mode(outside.path()), 0o755);
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_changes_leave_one_supervisor() {
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            for round in 0..5 {
                m.put(sleeper("web")).await.unwrap();
                let tasks: Vec<_> = (0..12)
                    .map(|i| {
                        let m = m.clone();
                        tokio::spawn(async move {
                            // A change after a delete finds no service.
                            match i % 6 {
                                0..=2 => drop(m.put(sleeper("web")).await.unwrap()),
                                3 => drop(m.control("web", ServiceAction::Restart).await),
                                4 => drop(m.control("web", ServiceAction::Stop).await),
                                _ => drop(m.delete("web").await),
                            }
                        })
                    })
                    .collect();
                for t in tasks {
                    t.await.unwrap();
                }
                m.put(sleeper("web")).await.unwrap();
                eventually("one process", || processes(&m, "web") == 1).await;
                // Longer than the backoff: a second supervisor would show.
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert_eq!(processes(&m, "web"), 1, "round {round}");

                if round % 2 == 0 {
                    let s = m.control("web", ServiceAction::Stop).await.unwrap();
                    assert_eq!(s.state, ServiceState::Stopped as i32);
                } else {
                    m.delete("web").await.unwrap();
                }
                for _ in 0..20 {
                    assert_eq!(processes(&m, "web"), 0, "round {round}");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            m.delete("web").await.unwrap();
            assert!(m.delete("web").await.is_err());
            assert!(m.list().is_empty());
            assert_eq!(
                std::fs::read_dir(data.path().join("services"))
                    .unwrap()
                    .count(),
                0
            );
            assert!(m.locks.lock().unwrap().is_empty());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_change_finishes_when_its_caller_goes_away() {
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            let slow = "trap 'sleep 1; exit 0' TERM; echo up; while :; do sleep 0.1; done";
            m.put(shell("web", slow)).await.unwrap();
            eventually("the trap", || !m.logs("web", 0).unwrap().0.is_empty()).await;
            let dropped = tokio::time::timeout(Duration::from_millis(100), m.delete("web")).await;
            assert!(dropped.is_err());
            // The next change waits for it.
            assert!(m.control("web", ServiceAction::Start).await.is_err());
            assert!(m.list().is_empty());
            assert_eq!(processes(&m, "web"), 0);
            eventually("no locks", || m.locks.lock().unwrap().is_empty()).await;
        }

        #[tokio::test]
        async fn a_cancelled_waiter_leaves_no_lock() {
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            let held = NameLease::acquire(m.clone(), "web").await;
            let other = NameLease::acquire(m.clone(), "api").await;
            let wait = NameLease::acquire(m.clone(), "web");
            assert!(tokio::time::timeout(Duration::from_millis(20), wait)
                .await
                .is_err());
            let mut waiter = Box::pin(NameLease::acquire(m.clone(), "web"));
            assert!(tokio::time::timeout(Duration::from_millis(20), &mut waiter)
                .await
                .is_err());
            drop(held);
            assert_eq!(m.locks.lock().unwrap().len(), 2);
            drop(waiter);
            drop(other);
            assert!(m.locks.lock().unwrap().is_empty());
        }

        fn probed(script: &str, timeout: Duration) -> ServiceSpec {
            let mut spec = sleeper("web");
            spec.probe = Some(HealthProbe {
                exec: shell("probe", script).config,
                interval: Some(crate::util::proto_duration(Duration::from_millis(50))),
                timeout: Some(crate::util::proto_duration(timeout)),
                start_period: Some(crate::util::proto_duration(Duration::from_secs(600))),
                ..Default::default()
            });
            spec
        }

        fn live(m: &ServiceManager) -> Live {
            m.unit("web").unwrap().state.lock().unwrap().clone()
        }

        /// Runs itself again: the token is in the daemon's own environment.
        #[test]
        fn a_check_does_not_get_the_access_token() {
            const NAME: &str =
                "process::services::tests::running::a_check_does_not_get_the_access_token";
            if std::env::var_os("CUA_ENV_TOKEN").is_none() {
                let status = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", NAME])
                    .env("CUA_ENV_TOKEN", "secret")
                    .status()
                    .unwrap();
                assert!(status.success());
                return;
            }
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let data = tempfile::tempdir().unwrap();
                let m = start(data.path());
                let script = r#"echo "token=$CUA_ENV_TOKEN" >&2; exit 1"#;
                m.put(probed(script, Duration::from_secs(10)))
                    .await
                    .unwrap();
                eventually("a check", || !live(&m).probe_error.is_empty()).await;
                let error = live(&m).probe_error;
                assert!(error.ends_with(": token="), "{error}");
                m.delete("web").await.unwrap();
            });
        }

        #[tokio::test]
        async fn a_check_that_takes_too_long_leaves_nothing_running() {
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            let pid_file = data.path().join("pid");
            let script = format!(
                "test -e {0} && exit 0; sleep 20 & echo $! > {0}; wait",
                pid_file.display()
            );
            m.put(probed(&script, Duration::from_millis(500)))
                .await
                .unwrap();
            // Checked again, so the first check timed out.
            eventually("a healthy check", || {
                live(&m).state == ServiceState::Running && pid_file.exists()
            })
            .await;
            let pid = std::fs::read_to_string(&pid_file).unwrap();
            let pid: libc::pid_t = pid.trim().parse().unwrap();
            assert!(pid > 1);
            let deadline = Instant::now() + Duration::from_secs(5);
            // SAFETY: signal 0 only asks whether the process exists.
            while unsafe { libc::kill(pid, 0) } == 0 {
                assert!(Instant::now() < deadline, "the check's child still runs");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            m.delete("web").await.unwrap();
        }

        #[tokio::test]
        async fn an_endless_backoff_is_only_a_long_one() {
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            let mut spec = shell("web", "exit 1");
            spec.backoff_min = Some(crate::util::proto_duration(Duration::from_secs(
                i64::MAX as u64,
            )));
            m.put(spec).await.unwrap();
            let unit = m.unit("web").unwrap();
            eventually("a backoff", || {
                let status = m.status_of(&unit);
                status.state == ServiceState::Backoff as i32 && status.next_start_at.is_some()
            })
            .await;
            m.delete("web").await.unwrap();
        }

        #[test]
        fn output_left_out_of_the_older_log_is_reported() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _guard = runtime.enter();
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            m.insert(sleeper("web"));
            private_dir(&m.dir).unwrap();
            std::fs::write(m.dir.join("web.log.1"), b"older").unwrap();
            std::fs::write(m.log_path("web"), b"new").unwrap();
            assert_eq!(m.logs("web", 8).unwrap(), (b"oldernew".to_vec(), false));
            assert_eq!(m.logs("web", 5).unwrap(), (b"ernew".to_vec(), true));
            // The current log alone fills the request.
            assert_eq!(m.logs("web", 3).unwrap(), (b"new".to_vec(), true));
        }

        #[test]
        fn the_end_of_a_huge_log_is_read_alone() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _guard = runtime.enter();
            let data = tempfile::tempdir().unwrap();
            let m = start(data.path());
            m.insert(sleeper("web"));
            private_dir(&m.dir).unwrap();
            let mut log = File::create(m.log_path("web")).unwrap();
            // Sparse, and more than any machine could load; the smaller size
            // is for file systems that refuse the larger.
            let size = [1u64 << 54, 1 << 43]
                .into_iter()
                .find(|size| log.set_len(*size).is_ok())
                .unwrap();
            log.seek(io::SeekFrom::Start(size)).unwrap();
            log.write_all(b"the end").unwrap();
            let (tail, truncated) = m.logs("web", 7).unwrap();
            assert_eq!(tail, b"the end");
            assert!(truncated);
        }
    }

    /// Answers each HTTPS request with `status`.
    fn https_server(
        identity: &cua_mesh::NodeIdentity,
        status: &'static str,
    ) -> std::net::SocketAddr {
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![identity.cert_der.clone().into()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(identity.cert_key_der.clone()).into(),
        )
        .unwrap();
        let config = Arc::new(config);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let tls = rustls::ServerConnection::new(config.clone()).unwrap();
                let mut stream = rustls::StreamOwned::new(tls, socket);
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") && matches!(stream.read(&mut byte), Ok(1)) {
                    request.push(byte[0]);
                }
                if request.starts_with(b"GET /health ") {
                    let _ = write!(stream, "HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
                    stream.conn.send_close_notify();
                    let _ = stream.flush();
                }
            }
        });
        addr
    }

    /// Runs itself again per case: the system's certificates come from
    /// `SSL_CERT_FILE`, which is one setting for the whole process.
    #[test]
    fn https_probes_verify_the_certificate() {
        const CASE: &str = "CUA_TEST_HTTPS_PROBE";
        if let Ok(case) = std::env::var(CASE) {
            let (url, addr) = case.split_once(' ').unwrap();
            let host = reqwest::Url::parse(url).unwrap();
            let client = probe_client_builder(url)
                .resolve(host.host_str().unwrap(), addr.parse().unwrap())
                .build()
                .unwrap();
            let probe = HealthProbe {
                http: url.into(),
                ..Default::default()
            };
            let result = tokio::runtime::Runtime::new().unwrap().block_on(async {
                let ctx = crate::context::ServerContext::new(Default::default(), None);
                check(&ProcessManager::new(ctx), &probe, Some(&client)).await
            });
            println!("probe result: {result:?}");
            return;
        }
        let trusted = cua_mesh::NodeIdentity::generate().unwrap();
        let other = cua_mesh::NodeIdentity::generate().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let roots = dir.path().join("roots.pem");
        std::fs::write(
            &roots,
            format!(
                "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
                b64(&trusted.cert_der)
            ),
        )
        .unwrap();
        for (identity, status, host, want) in [
            (&trusted, "200 OK", "cua-mesh", "Ok(())"),
            (&trusted, "302 Found", "cua-mesh", "Ok(())"),
            (&trusted, "503 Service Unavailable", "cua-mesh", ": 503 "),
            (&trusted, "200 OK", "other.invalid", "certificate"),
            (&other, "200 OK", "cua-mesh", "certificate"),
        ] {
            let addr = https_server(identity, status);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process::services::tests::https_probes_verify_the_certificate",
                    "--nocapture",
                ])
                .env(
                    CASE,
                    format!("https://{host}:{}/health {addr}", addr.port()),
                )
                .env("SSL_CERT_FILE", &roots)
                .env_remove("SSL_CERT_DIR")
                .output()
                .unwrap();
            let output = String::from_utf8_lossy(&output.stdout).into_owned();
            let result = output
                .lines()
                .find_map(|l| l.split_once("probe result: "))
                .unwrap_or_else(|| panic!("no result: {output}"))
                .1;
            assert_eq!(
                result == "Ok(())",
                want == "Ok(())",
                "{host} {status}: {result}"
            );
            assert!(result.contains(want), "{host} {status}: {result}");
        }
    }

    #[tokio::test]
    async fn http_probes_check_the_status() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/health", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for status in ["204 No Content", "500 Internal Server Error"] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = socket.read(&mut [0; 1024]).await.unwrap();
                let answer = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
                socket.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        let client = probe_client(&url).await.unwrap();
        assert_eq!(http_probe(&client, &url).await, Ok(()));
        assert!(http_probe(&client, &url).await.unwrap_err().contains("500"));
        assert!(http_probe(&client, &url).await.is_err());
    }
}
