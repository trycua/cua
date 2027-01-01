//! The gateway's objects: apps, secrets, volumes, images, mounts,
//! sandboxes, snapshots, dicts and queues, persisted as one 0600 JSON file
//! (`$CUA_HOME/compat/modal/objects.json`). Every object is owned by the
//! API key that made it; a key sees only its own.

use crate::statefile::StateFile;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Tags = BTreeMap<String, String>;

pub fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppRec {
    pub id: String,
    pub key_id: String,
    pub name: Option<String>,
    pub environment: String,
    pub description: String,
    pub created_at: f64,
    /// An ephemeral app (`app.run()`), stopped when its client leaves.
    pub ephemeral: bool,
    #[serde(default)]
    pub stopped: bool,
    #[serde(default)]
    pub tags: Tags,
    /// Last client heartbeat (ephemeral apps).
    #[serde(default)]
    pub heartbeat_at: f64,
    /// The layout `AppPublish` recorded: function tag -> id, class tag -> id.
    #[serde(default)]
    pub function_ids: BTreeMap<String, String>,
    #[serde(default)]
    pub class_ids: BTreeMap<String, String>,
    /// Deployment name and time (`App.deploy`).
    #[serde(default)]
    pub deployed_at: f64,
    #[serde(default)]
    pub deployment_version: i32,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SecretRec {
    pub id: String,
    pub key_id: String,
    pub name: Option<String>,
    pub environment: String,
    pub created_at: f64,
    pub app_id: Option<String>,
    pub env: BTreeMap<String, String>,
}

impl std::fmt::Debug for SecretRec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretRec")
            .field("id", &self.id)
            .field("key_id", &self.key_id)
            .field("name", &self.name)
            .field("env", &self.env.keys())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeRec {
    pub id: String,
    pub key_id: String,
    pub name: Option<String>,
    pub environment: String,
    pub created_at: f64,
    /// Modal volume version (1 or 2).
    pub version: i32,
    /// Directory name under the volume store.
    pub store: String,
    /// Commit counter (`VolumeCommit`).
    #[serde(default)]
    pub commits: u64,
    /// Last heartbeat of an ephemeral volume's client.
    #[serde(default)]
    pub heartbeat_at: f64,
    /// Made with `Volume.ephemeral()`: deleted when its client goes away.
    #[serde(default)]
    pub ephemeral: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountRec {
    pub id: String,
    pub key_id: String,
    pub name: Option<String>,
    pub created_at: f64,
    pub files: Vec<MountFileRec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountFileRec {
    pub filename: String,
    pub sha256: String,
    pub size: u64,
    pub mode: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvRec {
    pub name: String,
    pub key_id: String,
    pub created_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DictRec {
    pub id: String,
    pub key_id: String,
    pub name: Option<String>,
    pub environment: String,
    pub created_at: f64,
    pub app_id: Option<String>,
    /// `(key, value)`, both hex-encoded bytes, in insertion order.
    #[serde(default)]
    pub items: Vec<(String, String)>,
    #[serde(default)]
    pub heartbeat_at: f64,
    #[serde(default)]
    pub ephemeral: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueRec {
    pub id: String,
    pub key_id: String,
    pub name: Option<String>,
    pub environment: String,
    pub created_at: f64,
    pub app_id: Option<String>,
    /// partition key (hex) -> `(entry id, value hex)` in order
    #[serde(default)]
    pub partitions: BTreeMap<String, Vec<(u64, String)>>,
    #[serde(default)]
    pub next_entry: u64,
    #[serde(default)]
    pub heartbeat_at: f64,
    #[serde(default)]
    pub ephemeral: bool,
}

/// A Function: the client's `Function` message (prost bytes, base64) and
/// what the gateway tracks around it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionRec {
    pub id: String,
    pub key_id: String,
    pub app_id: String,
    /// The function's tag in the app (`square`, `Cls.method`).
    pub name: String,
    /// `FunctionCreate` happened (precreated records have no definition).
    #[serde(default)]
    pub created: bool,
    /// `api.Function`, prost-encoded then base64.
    #[serde(default)]
    pub definition: String,
    /// `api.FunctionData` the same way (a create with ranked GPU functions).
    #[serde(default)]
    pub data: String,
    pub created_at: f64,
    /// For a bound copy (`FunctionBindParams`): the unbound function and the
    /// serialized parameters.
    #[serde(default)]
    pub base_function_id: Option<String>,
    #[serde(default)]
    pub bound_params: Option<String>,
    /// Autoscaler settings the client updated (`update_autoscaler`).
    #[serde(default)]
    pub min_containers: Option<u32>,
    #[serde(default)]
    pub max_containers: Option<u32>,
    #[serde(default)]
    pub buffer_containers: Option<u32>,
    #[serde(default)]
    pub scaledown_window: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassRec {
    pub id: String,
    pub key_id: String,
    pub app_id: String,
    pub name: String,
    /// `(method name, function id)`, with the service function first.
    pub methods: Vec<(String, String)>,
    pub created_at: f64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Data {
    #[serde(default)]
    pub functions: BTreeMap<String, FunctionRec>,
    #[serde(default)]
    pub classes: BTreeMap<String, ClassRec>,
    #[serde(default)]
    pub apps: BTreeMap<String, AppRec>,
    #[serde(default)]
    pub secrets: BTreeMap<String, SecretRec>,
    #[serde(default)]
    pub volumes: BTreeMap<String, VolumeRec>,
    #[serde(default)]
    pub mounts: BTreeMap<String, MountRec>,
    #[serde(default)]
    pub images: BTreeMap<String, super::image::ImageRec>,
    #[serde(default)]
    pub sandboxes: BTreeMap<String, super::sandbox::SandboxRec>,
    #[serde(default)]
    pub snapshots: BTreeMap<String, super::sandbox::SnapshotRec>,
    #[serde(default)]
    pub dicts: BTreeMap<String, DictRec>,
    #[serde(default)]
    pub queues: BTreeMap<String, QueueRec>,
    #[serde(default)]
    pub environments: BTreeMap<String, EnvRec>,
    /// `Image.publish` names: `<key id>/<tag>` -> image id.
    #[serde(default)]
    pub image_tags: BTreeMap<String, String>,
}

/// The persisted objects. Critical sections are short. The file (atomic,
/// 0600) is written behind: a writer marks the state dirty and a thread
/// saves it at most every 25 ms (and once more when the `Db` is dropped), so
/// a burst of writes costs one save however large the state has grown.
pub struct Db {
    file: Option<std::sync::Arc<StateFile>>,
    data: std::sync::Arc<Mutex<Data>>,
    flush: std::sync::Arc<Flush>,
    flusher: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Default)]
struct Flush {
    state: Mutex<(bool, bool)>, // (dirty, stop)
    cv: std::sync::Condvar,
    /// Held from reading the data to having written it, so an older state is
    /// never written over a newer one.
    saving: Mutex<()>,
}

/// How long the saver waits to try a failed save again.
const SAVE_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether the state is saved; when not, it still counts as unsaved.
fn save(file: &StateFile, data: &Mutex<Data>, flush: &Flush, only_if_dirty: bool) -> bool {
    let _saving = flush.saving.lock().unwrap_or_else(|e| e.into_inner());
    // Cleared under `saving`: whoever holds that lock and finds the state
    // clean knows that no save is still to come.
    let dirty = std::mem::take(&mut flush.state.lock().expect("flush").0);
    if only_if_dirty && !dirty {
        return true;
    }
    let body = serde_json::to_vec(&*data.lock().expect("db lock")).expect("objects");
    if let Err(e) = file.write(&body) {
        tracing::warn!("compat: saving {}: {e}", file.path().display());
        flush.state.lock().expect("flush").0 = true;
        flush.cv.notify_one();
        return false;
    }
    true
}

impl Db {
    /// Loads `path` (missing: empty). `None`: in memory (tests).
    pub fn open(path: Option<PathBuf>) -> std::io::Result<Db> {
        let (file, data) = match &path {
            Some(p) => {
                let (f, data) = StateFile::open::<Data>(p)?;
                (Some(std::sync::Arc::new(f)), data)
            }
            None => (None, Data::default()),
        };
        let data = std::sync::Arc::new(Mutex::new(data));
        let flush = std::sync::Arc::new(Flush::default());
        let flusher = file.clone().map(|f| {
            let (data, flush) = (data.clone(), flush.clone());
            std::thread::spawn(move || {
                loop {
                    let stop = {
                        let mut st = flush.state.lock().expect("flush");
                        while !st.0 && !st.1 {
                            st = flush.cv.wait(st).expect("flush");
                        }
                        st.1
                    };
                    if !stop {
                        // Let a burst of writes land before saving.
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    let saved = save(&f, &data, &flush, true);
                    if stop {
                        return;
                    }
                    if !saved {
                        let st = flush.state.lock().expect("flush");
                        let _ = flush.cv.wait_timeout_while(st, SAVE_RETRY, |st| !st.1);
                    }
                }
            })
        });
        Ok(Db {
            file,
            data,
            flush,
            flusher: Mutex::new(flusher),
        })
    }

    pub fn read<R>(&self, f: impl FnOnce(&Data) -> R) -> R {
        f(&self.data.lock().expect("db lock"))
    }

    /// Mutates; the save follows shortly.
    pub fn write<R>(&self, f: impl FnOnce(&mut Data) -> R) -> R {
        let r = f(&mut self.data.lock().expect("db lock"));
        if self.file.is_some() {
            self.flush.state.lock().expect("flush").0 = true;
            self.flush.cv.notify_one();
        }
        r
    }

    /// Saves now (what a graceful stop and the tests use).
    pub fn flush(&self) {
        if let Some(f) = &self.file {
            save(f, &self.data, &self.flush, false);
        }
    }

    /// Returns once every write so far is saved, and saves nothing when there
    /// was none: no save follows until the next write.
    #[cfg(test)]
    pub fn settle(&self) {
        if let Some(f) = &self.file {
            save(f, &self.data, &self.flush, true);
        }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if let Some(h) = self.flusher.lock().expect("flusher").take() {
            self.flush.state.lock().expect("flush").1 = true;
            self.flush.cv.notify_one();
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> EnvRec {
        EnvRec {
            name: name.into(),
            key_id: "k".into(),
            created_at: 1.0,
        }
    }

    #[test]
    fn writes_are_saved_behind_and_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("objects.json");
        let db = Db::open(Some(path.clone())).unwrap();
        for i in 0..200 {
            db.write(|d| {
                d.environments
                    .insert(format!("k/{i}"), env(&format!("e{i}")));
            });
        }
        // Saved soon after the burst, without a flush.
        let mut saved = false;
        for _ in 0..100 {
            if std::fs::read(&path).is_ok_and(|b| b.len() > 100) {
                saved = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(saved, "the state was never saved");
        db.write(|d| {
            d.environments.insert("k/last".into(), env("last"));
        });
        drop(db); // a final save
        let again = Db::open(Some(path)).unwrap();
        assert_eq!(again.read(|d| d.environments.len()), 201);
        assert!(again.read(|d| d.environments.contains_key("k/last")));
    }

    /// However late the saver runs, nothing is saved after `settle`.
    #[test]
    fn no_save_follows_once_settled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("objects.json");
        let db = Db::open(Some(path.clone())).unwrap();
        let saving = db.flush.saving.lock().unwrap();
        db.write(|d| {
            d.environments.insert("k/x".into(), env("x"));
        });
        // The saver wakes up and waits for its turn. A write it has not saved
        // yet must still count as unsaved.
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            assert!(db.flush.state.lock().unwrap().0, "an unsaved write is lost");
        }
        assert!(!path.exists());
        drop(saving);
        db.settle();
        std::fs::remove_file(&path).unwrap();
        db.settle();
        drop(db); // the saver ends, after any save it still had to make
        assert!(!path.exists(), "saved again without a write");
    }

    #[test]
    fn a_failed_save_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("modal");
        let path = sub.join("objects.json");
        let db = Db::open(Some(path.clone())).unwrap();
        // A file where the directory should be: nothing can be written.
        std::fs::write(&sub, b"").unwrap();
        db.write(|d| {
            d.environments.insert("k/x".into(), env("x"));
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::fs::remove_file(&sub).unwrap();
        for _ in 0..100 {
            if path.is_file() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the change was never saved");
    }

    /// Its saver runs once more when it is dropped.
    #[test]
    fn a_stopped_gateway_does_not_save_over_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("objects.json");
        let old = Db::open(Some(path.clone())).unwrap();
        let new = Db::open(Some(path.clone())).unwrap();
        new.write(|d| {
            d.environments.insert("k/new".into(), env("new"));
        });
        new.flush();
        old.write(|d| {
            d.environments.insert("k/old".into(), env("old"));
        });
        drop(old);
        drop(new);
        let saved = Db::open(Some(path)).unwrap();
        let names = saved.read(|d| d.environments.keys().cloned().collect::<Vec<_>>());
        assert_eq!(names, ["k/new"]);
    }

    #[test]
    fn flush_saves_now() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("objects.json");
        let db = Db::open(Some(path.clone())).unwrap();
        db.write(|d| {
            d.environments.insert("k/x".into(), env("x"));
        });
        db.flush();
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(on_disk["environments"]["k/x"].is_object());
    }
}
