//! The gateway's records of the sandboxes it made, persisted so lifetimes
//! and access tokens survive a gateway restart, and the reaper that ends a
//! sandbox when its lifetime runs out (E2B's `timeout`, Daytona's
//! auto-stop): delete it, or suspend it when the record says so.

use crate::backend::{Backend, BackendError, Identity, Liveness};
use crate::statefile::StateFile;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Notify};

/// What happens when a sandbox's lifetime runs out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnTimeout {
    #[default]
    Kill,
    Pause,
}

/// One sandbox the gateway made.
#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    /// The provider-facing id.
    pub id: String,
    /// The Cua sandbox name.
    pub cua_name: String,
    /// Id of the API key that made it (only that key sees it).
    pub key_id: String,
    #[serde(default)]
    pub identity_daemon: Option<String>,
    #[serde(default)]
    pub identity_token: Option<String>,
    /// The template / snapshot it started from, as the client named it.
    pub template_id: String,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    /// Default environment of every process.
    #[serde(default)]
    pub env_vars: BTreeMap<String, String>,
    /// envd / toolbox access token.
    pub access_token: String,
    /// Required on get_host traffic when public traffic is off.
    #[serde(default)]
    pub traffic_token: Option<String>,
    pub started_at_ms: u64,
    /// Lifetime deadline (unix ms); `None`: no deadline.
    #[serde(default)]
    pub end_at_ms: Option<u64>,
    #[serde(default)]
    pub on_timeout: OnTimeout,
    /// After a pause at the deadline, delete this long later (Daytona's
    /// auto-delete after auto-stop); `None`: keep it.
    #[serde(default)]
    pub delete_after_pause_ms: Option<u64>,
    /// An absolute end regardless of activity (Daytona's `ttlMinutes`).
    #[serde(default)]
    pub hard_end_at_ms: Option<u64>,
    /// Resume a paused sandbox on the next request to it.
    #[serde(default)]
    pub auto_resume: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default = "yes")]
    pub internet: bool,
    pub cpus: u32,
    pub memory_mb: u64,
    pub disk_mb: u64,
    /// Checkpoint the gateway made for a fork of this sandbox's source, and
    /// holds until the last sandbox started from it is gone.
    #[serde(default)]
    pub held_checkpoint: Option<String>,
    /// Provider extras (Daytona labels, names, ...).
    #[serde(default)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record")
            .field("id", &self.id)
            .field("cua_name", &self.cua_name)
            .field("key_id", &self.key_id)
            .field("identity_daemon", &self.identity_daemon)
            .field(
                "identity_token",
                &self.identity_token.as_ref().map(|_| "<redacted>"),
            )
            .field("template_id", &self.template_id)
            .field("alias", &self.alias)
            .field("metadata", &self.metadata)
            .field("env_vars", &self.env_vars.keys())
            .field("access_token", &"<redacted>")
            .field(
                "traffic_token",
                &self.traffic_token.as_ref().map(|_| "<redacted>"),
            )
            .field("started_at_ms", &self.started_at_ms)
            .field("end_at_ms", &self.end_at_ms)
            .field("on_timeout", &self.on_timeout)
            .field("delete_after_pause_ms", &self.delete_after_pause_ms)
            .field("hard_end_at_ms", &self.hard_end_at_ms)
            .field("auto_resume", &self.auto_resume)
            .field("paused", &self.paused)
            .field("internet", &self.internet)
            .field("cpus", &self.cpus)
            .field("memory_mb", &self.memory_mb)
            .field("disk_mb", &self.disk_mb)
            .field("held_checkpoint", &self.held_checkpoint)
            // Provider state, credentials among it: the names only.
            .field("extra", &self.extra.keys().collect::<Vec<_>>())
            .finish()
    }
}

fn yes() -> bool {
    true
}

impl Record {
    /// The end its policy sets (a pause, or the delete after one); a paused
    /// sandbox that is only resumed by hand has none.
    pub fn soft_end(&self) -> Option<u64> {
        (!self.paused || self.on_timeout == OnTimeout::Kill)
            .then_some(self.end_at_ms)
            .flatten()
    }

    pub fn identity(&self) -> Identity {
        Identity {
            daemon: self.identity_daemon.clone(),
            token: self.identity_token.clone(),
        }
    }
}

/// The longest lifetime a deadline is computed for: a client's number beyond
/// it (u64::MAX milliseconds, say) must not wrap into the past.
const MAX_LIFETIME_MS: u64 = 100 * 365 * 24 * 3600 * 1000;

/// The deadline `ms` from now (at most 100 years away).
pub fn deadline_in(ms: u64) -> u64 {
    now_ms().saturating_add(ms.min(MAX_LIFETIME_MS))
}

/// The [`std::time::Instant`] `d` from now (at most 100 years away).
pub fn instant_in(d: Duration) -> std::time::Instant {
    std::time::Instant::now() + d.min(Duration::from_millis(MAX_LIFETIME_MS))
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Default, Serialize, Deserialize)]
struct Persisted {
    records: Vec<Record>,
    /// Snapshots made without a name (their id is all they have).
    #[serde(default)]
    unnamed: std::collections::BTreeSet<String>,
    /// Snapshots taken without memory (`create_snapshot(mode="filesystem")`):
    /// sandboxes made from them boot from the disk state.
    #[serde(default)]
    fs_only: std::collections::BTreeSet<String>,
    /// The API key id that made each snapshot (only that key sees it).
    #[serde(default)]
    snapshot_owners: BTreeMap<String, String>,
}

/// All records of one provider, persisted to `path` (0600).
pub struct Store {
    file: Option<Arc<StateFile>>,
    inner: Mutex<(HashMap<String, Record>, BTreeMap<String, u32>)>,
    unnamed: Mutex<std::collections::BTreeSet<String>>,
    fs_only: Mutex<std::collections::BTreeSet<String>>,
    snapshot_owners: Mutex<BTreeMap<String, String>>,
    /// Spaces in use that have no record: the ones snapshots are built in.
    held_spaces: Arc<std::sync::Mutex<HashSet<String>>>,
    /// Woken when a deadline changes: the reaper's (one waiter; a second
    /// waiter on the same `Notify` would steal its wake-up, so each
    /// consumer has its own).
    pub changed: Notify,
    /// The same, for the lifetime syncer ([`crate::lifetime::sync`]).
    pub synced: Notify,
    /// Woken when the state changed and should be written.
    dirty: Arc<Notify>,
    /// Held from reading the state to having written it, so an older state
    /// is never written over a newer one.
    saving: Arc<Mutex<()>>,
}

/// What [`Store::claim_snapshot`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// The name was free.
    New,
    /// The key already had it.
    Held,
}

/// A claim on a Space without a record ([`Store::hold_space`]).
pub struct HeldSpace {
    held: Arc<std::sync::Mutex<HashSet<String>>>,
    name: String,
}

impl Drop for HeldSpace {
    fn drop(&mut self) {
        self.held.lock().expect("held spaces").remove(&self.name);
    }
}

/// How long the writer waits to coalesce a burst of changes into one write.
const WRITE_BEHIND: Duration = Duration::from_millis(50);
/// How long the writer waits to try a failed write again, doubled each time.
const SAVE_RETRY: Duration = Duration::from_millis(500);
const SAVE_RETRY_MAX: Duration = Duration::from_secs(30);

impl Store {
    /// Loads `path` (missing: empty). `None`: in memory only (tests).
    pub fn open(path: Option<PathBuf>) -> std::io::Result<Arc<Store>> {
        let (file, persisted) = match &path {
            Some(p) => {
                let (f, persisted) = StateFile::open::<Persisted>(p)?;
                (Some(Arc::new(f)), persisted)
            }
            None => (None, Persisted::default()),
        };
        // Counted again from the records: a fork that a stop interrupted holds
        // its checkpoint no longer.
        let mut held = BTreeMap::new();
        for cp in persisted
            .records
            .iter()
            .filter_map(|r| r.held_checkpoint.as_ref())
        {
            *held.entry(cp.clone()).or_default() += 1;
        }
        let map = persisted
            .records
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect();
        let store = Arc::new(Store {
            file,
            inner: Mutex::new((map, held)),
            unnamed: Mutex::new(persisted.unnamed),
            fs_only: Mutex::new(persisted.fs_only),
            snapshot_owners: Mutex::new(persisted.snapshot_owners),
            held_spaces: Arc::default(),
            changed: Notify::new(),
            synced: Notify::new(),
            dirty: Arc::new(Notify::new()),
            saving: Arc::default(),
        });
        // Writes are coalesced off the request path: with hundreds of
        // sandboxes a full rewrite per update would serialise everything.
        if store.file.is_some() && tokio::runtime::Handle::try_current().is_ok() {
            let weak = Arc::downgrade(&store);
            let dirty = store.dirty.clone();
            tokio::spawn(async move {
                loop {
                    dirty.notified().await;
                    tokio::time::sleep(WRITE_BEHIND).await;
                    let mut wait = SAVE_RETRY;
                    loop {
                        let Some(s) = weak.upgrade() else { return };
                        if s.flush().await {
                            break;
                        }
                        drop(s);
                        // The state would otherwise stay unsaved until the next
                        // change, and a restart lose what is running.
                        tokio::time::sleep(wait).await;
                        wait = (wait * 2).min(SAVE_RETRY_MAX);
                    }
                }
            });
        }
        Ok(store)
    }

    /// Marks the state as changed; the writer persists it shortly.
    fn save(&self) {
        self.dirty.notify_one();
    }

    /// Writes the current state now (the writer calls this; so do shutdown
    /// paths and tests that reopen the file); whether it was written.
    pub async fn flush(&self) -> bool {
        let Some(file) = self.file.clone() else {
            return true;
        };
        let saving = self.saving.clone().lock_owned().await;
        let mut records: Vec<Record> = self.inner.lock().await.0.values().cloned().collect();
        let unnamed = self.unnamed.lock().await.clone();
        let fs_only = self.fs_only.lock().await.clone();
        let snapshot_owners = self.snapshot_owners.lock().await.clone();
        records.sort_by(|a, b| a.id.cmp(&b.id));
        let written = tokio::task::spawn_blocking(move || {
            let body = serde_json::to_vec_pretty(&Persisted {
                records,
                unnamed,
                fs_only,
                snapshot_owners,
            })
            .expect("state");
            let written = file.write(&body);
            // Released by the write, not by a caller that stopped waiting.
            drop(saving);
            written
        })
        .await;
        match written {
            Ok(Ok(())) => return true,
            Ok(Err(e)) => tracing::warn!("compat: saving the state: {e}"),
            Err(e) => tracing::warn!("compat: saving the state: {e}"),
        }
        false
    }

    /// Claims the Space `name`, which gets no record, until the result is
    /// dropped: the sweeper would take a build that runs for long for a
    /// Space nobody owns.
    pub fn hold_space(&self, name: &str) -> HeldSpace {
        self.held_spaces
            .lock()
            .expect("held spaces")
            .insert(name.to_string());
        HeldSpace {
            held: self.held_spaces.clone(),
            name: name.to_string(),
        }
    }

    /// The Cua names of every Space in use: the records' and the held ones.
    pub async fn claimed_spaces(&self) -> HashSet<String> {
        let mut names = self.held_spaces.lock().expect("held spaces").clone();
        let g = self.inner.lock().await;
        names.extend(g.0.values().map(|r| r.cua_name.clone()));
        names
    }

    pub async fn insert(&self, r: Record) {
        let mut g = self.inner.lock().await;
        if let Some(cp) = &r.held_checkpoint {
            *g.1.entry(cp.clone()).or_default() += 1;
        }
        g.0.insert(r.id.clone(), r);
        drop(g);
        self.save();
        self.changed.notify_one();
        self.synced.notify_one();
    }

    pub async fn get(&self, id: &str) -> Option<Record> {
        self.inner.lock().await.0.get(id).cloned()
    }

    /// Finds the earliest record (by `started_at_ms`, then `id`) matching
    /// `pred`, without cloning or sorting non-matching records.
    pub async fn find(&self, pred: impl Fn(&Record) -> bool) -> Option<Record> {
        self.inner
            .lock()
            .await
            .0
            .values()
            .filter(|r| pred(r))
            .min_by(|a, b| {
                a.started_at_ms
                    .cmp(&b.started_at_ms)
                    .then_with(|| a.id.cmp(&b.id))
            })
            .cloned()
    }

    pub async fn all(&self) -> Vec<Record> {
        let mut v: Vec<Record> = self.inner.lock().await.0.values().cloned().collect();
        v.sort_by(|a, b| {
            a.started_at_ms
                .cmp(&b.started_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        v
    }

    /// Updates a record in place; `None` when it does not exist.
    pub async fn update<T>(&self, id: &str, f: impl FnOnce(&mut Record) -> T) -> Option<T> {
        let mut g = self.inner.lock().await;
        let out = g.0.get_mut(id).map(f)?;
        drop(g);
        self.save();
        self.changed.notify_one();
        self.synced.notify_one();
        Some(out)
    }

    /// Removes a record; returns it and the held checkpoint that is now
    /// unused (to delete), if any.
    pub async fn remove(&self, id: &str) -> Option<(Record, Option<String>)> {
        let mut g = self.inner.lock().await;
        let r = g.0.remove(id)?;
        let mut release = None;
        if let Some(cp) = &r.held_checkpoint
            && let_go(&mut g.1, cp)
        {
            release = Some(cp.clone());
        }
        drop(g);
        self.save();
        Some((r, release))
    }

    /// Makes `checkpoint`, about to be taken for a fork, the API key
    /// `key_id`'s and holds it until [`Store::release_checkpoint`]: no other
    /// key sees it, and a fork that ends early does not take it from its
    /// siblings.
    pub async fn hold_checkpoint(&self, checkpoint: &str, key_id: &str) {
        self.snapshot_owners
            .lock()
            .await
            .insert(checkpoint.to_string(), key_id.to_string());
        *self
            .inner
            .lock()
            .await
            .1
            .entry(checkpoint.to_string())
            .or_default() += 1;
        self.save();
    }

    /// Ends one [`Store::hold_checkpoint`]; whether nothing holds the
    /// checkpoint any more (it is to be deleted: [`delete_checkpoint`]).
    pub async fn release_checkpoint(&self, checkpoint: &str) -> bool {
        let_go(&mut self.inner.lock().await.1, checkpoint)
    }

    /// Remembers that snapshot `id` was made without a name.
    pub async fn mark_unnamed(&self, id: &str) {
        self.unnamed.lock().await.insert(id.to_string());
        self.save();
    }

    /// Whether snapshot `id`, as it was just saved, has the disk alone.
    pub async fn set_fs_only(&self, id: &str, fs_only: bool) {
        let mut g = self.fs_only.lock().await;
        if fs_only {
            g.insert(id.to_string());
        } else {
            g.remove(id);
        }
        drop(g);
        self.save();
    }

    pub async fn is_fs_only(&self, id: &str) -> bool {
        self.fs_only.lock().await.contains(id)
    }

    pub async fn is_unnamed(&self, id: &str) -> bool {
        self.unnamed.lock().await.contains(id)
    }

    /// Takes the snapshot name `id` for the API key `key_id`; `None` when it
    /// is another key's.
    pub async fn claim_snapshot(&self, id: &str, key_id: &str) -> Option<Claim> {
        let mut owners = self.snapshot_owners.lock().await;
        match owners.get(id) {
            Some(o) if o == key_id => Some(Claim::Held),
            Some(_) => None,
            None => {
                owners.insert(id.to_string(), key_id.to_string());
                drop(owners);
                self.save();
                Some(Claim::New)
            }
        }
    }

    /// Whether the API key `key_id` may see and use the checkpoint `id`: not
    /// when another key made it. One no gateway key made (with `cua`, or by
    /// an earlier version) is everybody's.
    pub async fn may_use_snapshot(&self, id: &str, key_id: &str) -> bool {
        self.snapshot_owners
            .lock()
            .await
            .get(id)
            .is_none_or(|o| o == key_id)
    }

    pub async fn forget_snapshot(&self, id: &str) {
        self.snapshot_owners.lock().await.remove(id);
        self.unnamed.lock().await.remove(id);
        self.fs_only.lock().await.remove(id);
        self.save();
    }

    /// Whether `checkpoint` is one the gateway holds for forks.
    pub async fn is_held(&self, checkpoint: &str) -> bool {
        self.inner.lock().await.1.contains_key(checkpoint)
    }

    /// The earliest deadline of a running record, leaving out `skip` (the
    /// ones being ended right now).
    async fn next_deadline(
        &self,
        skip: &std::collections::HashSet<String>,
    ) -> Option<(u64, String)> {
        self.inner
            .lock()
            .await
            .0
            .values()
            .filter(|r| !skip.contains(&r.id))
            .flat_map(|r| {
                [r.soft_end(), r.hard_end_at_ms]
                    .into_iter()
                    .flatten()
                    .map(|t| (t, r.id.clone()))
                    .collect::<Vec<_>>()
            })
            .min()
    }
}

/// Takes one hold off `checkpoint`; whether that was the last.
fn let_go(held: &mut BTreeMap<String, u32>, checkpoint: &str) -> bool {
    let Some(n) = held.get_mut(checkpoint) else {
        return false;
    };
    *n = n.saturating_sub(1);
    let last = *n == 0;
    if last {
        held.remove(checkpoint);
    }
    last
}

/// Deletes a checkpoint the gateway made. One that could not be deleted
/// keeps its owner: without one, every key could see and use it.
pub async fn delete_checkpoint(
    store: &Store,
    backend: &dyn Backend,
    who: &Identity,
    checkpoint: &str,
) {
    match backend.delete_checkpoint(who, checkpoint).await {
        Ok(_) | Err(BackendError::NotFound(_)) => store.forget_snapshot(checkpoint).await,
        Err(e) => tracing::warn!("compat: deleting checkpoint {checkpoint}: {e}"),
    }
}

/// Ends sandboxes whose lifetime ran out, forever (spawn it once). Each is
/// ended in its own task: deleting a VM can take many seconds and must not
/// hold up the ones behind it.
pub async fn reaper(store: Arc<Store>, backend: Arc<dyn Backend>) {
    let inflight: Arc<std::sync::Mutex<std::collections::HashSet<String>>> = Default::default();
    loop {
        let skip = inflight.lock().expect("inflight").clone();
        let next = store.next_deadline(&skip).await;
        let now = now_ms();
        match next {
            Some((at, id)) if at <= now => {
                inflight.lock().expect("inflight").insert(id.clone());
                let (store, backend, inflight) = (store.clone(), backend.clone(), inflight.clone());
                tokio::spawn(async move {
                    expire(&store, backend.as_ref(), &id).await;
                    inflight.lock().expect("inflight").remove(&id);
                    store.changed.notify_one();
                });
            }
            Some((at, _)) => {
                let wait = Duration::from_millis((at - now).min(60_000));
                let _ = tokio::time::timeout(wait, store.changed.notified()).await;
            }
            None => {
                let _ =
                    tokio::time::timeout(Duration::from_secs(60), store.changed.notified()).await;
            }
        }
    }
}

/// Ends one sandbox whose lifetime ran out, as its policy says. A lifetime
/// extended since the caller looked leaves it alone.
pub async fn expire(store: &Store, backend: &dyn Backend, id: &str) {
    let Some(r) = store.get(id).await else { return };
    if r.hard_end_at_ms.is_some_and(|t| t <= now_ms()) {
        kill(store, backend, id).await;
        return;
    }
    if r.soft_end().is_none_or(|t| t > now_ms()) {
        return;
    }
    if r.paused {
        // Paused with a delete scheduled (auto-delete after auto-stop).
        kill(store, backend, id).await;
        return;
    }
    match r.on_timeout {
        OnTimeout::Pause => match backend.suspend(&r.identity(), &r.cua_name).await {
            Ok(()) => {
                store
                    .update(id, |r| {
                        r.paused = true;
                        // Auto-pause without memory (`lifecycle` with a
                        // filesystem-only pause) comes back from the disk.
                        if r.extra
                            .get("auto_pause_memory")
                            .and_then(serde_json::Value::as_bool)
                            == Some(false)
                        {
                            r.extra
                                .insert("reboot_on_resume".into(), serde_json::Value::Bool(true));
                        }
                        match r.delete_after_pause_ms {
                            Some(d) => {
                                r.end_at_ms = Some(deadline_in(d));
                                r.on_timeout = OnTimeout::Kill;
                            }
                            None => r.end_at_ms = None,
                        }
                    })
                    .await;
            }
            Err(e) => {
                tracing::warn!("compat: pausing {id} at its timeout failed ({e}); deleting it");
                kill(store, backend, id).await;
            }
        },
        OnTimeout::Kill => {
            kill(store, backend, id).await;
        }
    }
}

/// Deletes a sandbox and its record (and a held checkpoint nobody uses any
/// more). Returns whether the sandbox existed.
pub async fn kill(store: &Store, backend: &dyn Backend, id: &str) -> bool {
    let Some((r, release)) = store.remove(id).await else {
        return false;
    };
    let who = r.identity();
    let existed = match backend.delete(&who, &r.cua_name).await {
        Ok(existed) => existed,
        Err(e) => {
            tracing::warn!("compat: deleting {} ({}): {e}", r.id, r.cua_name);
            true
        }
    };
    if let Some(cp) = release {
        delete_checkpoint(store, backend, &who, &cp).await;
    }
    existed
}

/// Drops records whose sandbox no longer exists (deleted outside the
/// gateway) — run at start.
pub async fn reconcile(store: &Store, backend: &dyn Backend) {
    for r in store.all().await {
        if let Ok(Liveness::Gone) = backend.liveness(&r.identity(), &r.cua_name).await {
            tracing::info!(
                "compat: {} ({}) is gone; dropping its record",
                r.id,
                r.cua_name
            );
            if let Some((r, Some(cp))) = store.remove(&r.id).await {
                delete_checkpoint(store, backend, &r.identity(), &cp).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{CreateSpec, Source, mock::MockBackend};

    fn rec(id: &str, cua: &str, end: Option<u64>) -> Record {
        Record {
            id: id.into(),
            cua_name: cua.into(),
            key_id: "k".into(),
            identity_daemon: None,
            identity_token: None,
            template_id: "base".into(),
            alias: None,
            metadata: BTreeMap::new(),
            env_vars: BTreeMap::new(),
            access_token: "t".into(),
            traffic_token: None,
            started_at_ms: now_ms(),
            end_at_ms: end,
            on_timeout: OnTimeout::Kill,
            delete_after_pause_ms: None,
            hard_end_at_ms: None,
            auto_resume: false,
            paused: false,
            internet: true,
            cpus: 2,
            memory_mb: 2048,
            disk_mb: 0,
            held_checkpoint: None,
            extra: Default::default(),
        }
    }

    async fn made(b: &MockBackend, name: &str) {
        b.create(
            &Identity::default(),
            CreateSpec {
                name: name.into(),
                source: Source::Image(None),
                env: HashMap::new(),
                internet: true,
                place: Default::default(),
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn reaper_kills_at_the_deadline_and_pauses_when_asked() {
        let backend = Arc::new(MockBackend::new());
        made(&backend, "a").await;
        made(&backend, "b").await;
        let store = Store::open(None).unwrap();
        store.insert(rec("a", "a", Some(now_ms() + 150))).await;
        let mut b = rec("b", "b", Some(now_ms() + 150));
        b.on_timeout = OnTimeout::Pause;
        store.insert(b).await;
        tokio::spawn(reaper(store.clone(), backend.clone()));
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(store.get("a").await.is_none());
        let who = Identity::default();
        assert_eq!(backend.liveness(&who, "a").await.unwrap(), Liveness::Gone);
        let b = store.get("b").await.unwrap();
        assert!(b.paused && b.end_at_ms.is_none());
        assert_eq!(
            backend.liveness(&who, "b").await.unwrap(),
            Liveness::Suspended
        );
    }

    /// The lifetime syncer and the reaper both wait for deadline changes. They
    /// once shared one `Notify`, whose `notify_one` wakes a single waiter (the
    /// first to have queued): with the syncer queued first, it took the
    /// wake-up for a new short deadline and the reaper slept on its far one
    /// (up to 60 s). This builds exactly that order.
    #[tokio::test]
    async fn the_reaper_wakes_for_a_new_deadline_even_when_the_syncer_waited_first() {
        let backend = Arc::new(MockBackend::new());
        let store = Store::open(None).unwrap();
        made(&backend, "far").await;
        store
            .insert(rec("far", "far", Some(now_ms() + 600_000)))
            .await;
        // The syncer queues on the store's wake-up first, then the reaper.
        tokio::spawn(crate::lifetime::sync(store.clone(), backend.clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        tokio::spawn(reaper(store.clone(), backend.clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        // One new, short deadline: a single wake-up.
        made(&backend, "soon").await;
        store
            .insert(rec("soon", "soon", Some(now_ms() + 200)))
            .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            store.get("soon").await.is_none(),
            "the reaper missed the new deadline"
        );
        assert!(store.get("far").await.is_some());
    }

    /// The reaper picks a sandbox, and its client extends it before the
    /// reaper's task runs.
    #[tokio::test]
    async fn a_lifetime_extended_just_in_time_is_kept() {
        let backend = MockBackend::new();
        made(&backend, "a").await;
        let store = Store::open(None).unwrap();
        store.insert(rec("a", "a", Some(now_ms() + 60_000))).await;
        expire(&store, &backend, "a").await;
        assert!(store.get("a").await.is_some());
        assert_eq!(backend.names().await, ["a"]);
    }

    #[test]
    fn huge_lifetimes_do_not_wrap() {
        for ms in [0, 1000, u64::MAX / 2, u64::MAX] {
            let at = deadline_in(ms);
            assert!(at >= now_ms().saturating_sub(1000), "{ms}: {at}");
        }
        assert!(instant_in(Duration::MAX) > std::time::Instant::now());
    }

    #[tokio::test]
    async fn a_held_space_is_claimed_until_it_is_let_go() {
        let store = Store::open(None).unwrap();
        store.insert(rec("x", "cx", None)).await;
        let held = store.hold_space("build");
        assert_eq!(store.claimed_spaces().await.len(), 2);
        drop(held);
        assert_eq!(store.claimed_spaces().await, ["cx".to_string()].into());
    }

    #[tokio::test]
    async fn an_unreadable_state_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        std::fs::write(&p, b"{\"records\": [{\"id\": \"x\"").unwrap();
        assert!(Store::open(Some(p.clone())).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"{\"records\": [{\"id\": \"x\"");
    }

    #[test]
    fn debug_shows_no_secret_values() {
        let mut r = rec("x", "cx", None);
        r.env_vars.insert("TOKEN".into(), "hunter2".into());
        r.extra.insert("ssh".into(), "hunter3".into());
        let shown = format!("{r:?}");
        assert!(shown.contains("TOKEN"));
        assert!(!shown.contains("hunter"), "{shown}");
    }

    #[tokio::test]
    async fn state_survives_a_restart_with_0600() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        let store = Store::open(Some(p.clone())).unwrap();
        let mut r = rec("x", "cx", Some(42));
        r.held_checkpoint = Some("cp".into());
        store.insert(r).await;
        store.flush().await;
        let again = Store::open(Some(p.clone())).unwrap();
        assert_eq!(again.get("x").await.unwrap().end_at_ms, Some(42));
        assert!(again.is_held("cp").await);
        let (_, release) = again.remove("x").await.unwrap();
        assert_eq!(release.as_deref(), Some("cp"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    /// A gateway that was stopped still had a change to save when the next
    /// one had opened the state and dropped the sandboxes that were gone.
    #[tokio::test]
    async fn a_stopped_gateway_does_not_bring_its_records_back() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        let old = Store::open(Some(p.clone())).unwrap();
        old.insert(rec("gone", "gone", None)).await;
        assert!(old.flush().await);
        let new = Store::open(Some(p.clone())).unwrap();
        reconcile(&new, &MockBackend::new()).await;
        new.insert(rec("x", "cx", None)).await;
        assert!(new.flush().await);
        assert!(old.flush().await);
        let ids = |records: Vec<Record>| records.into_iter().map(|r| r.id).collect::<Vec<_>>();
        let saved = Store::open(Some(p)).unwrap();
        assert_eq!(ids(saved.all().await), ["x"]);
    }

    #[tokio::test]
    async fn a_failed_save_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("state");
        let p = sub.join("state.json");
        let store = Store::open(Some(p.clone())).unwrap();
        // A file where the directory should be: nothing can be written.
        std::fs::write(&sub, b"").unwrap();
        store.insert(rec("x", "cx", None)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::remove_file(&sub).unwrap();
        // No further change is made.
        for _ in 0..100 {
            if p.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let again = Store::open(Some(p)).unwrap();
        assert!(again.get("x").await.is_some(), "the change was never saved");
    }

    #[tokio::test]
    async fn held_checkpoint_is_released_by_the_last_holder() {
        let store = Store::open(None).unwrap();
        for id in ["f1", "f2"] {
            let mut r = rec(id, id, None);
            r.held_checkpoint = Some("cp".into());
            store.insert(r).await;
        }
        assert_eq!(store.remove("f1").await.unwrap().1, None);
        assert_eq!(store.remove("f2").await.unwrap().1.as_deref(), Some("cp"));
    }
}
