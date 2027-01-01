//! Volume mounts as Modal v1 volumes behave: a container sees a copy of the
//! volume, its changes are committed back in the background and when it
//! ends, and `reload` fetches what others committed.
//!
//! Cua Volume is guarded per Space (a Space reaches `public/` and its own
//! `spaces/<name>/`, nothing else without a grant a person approves), so the
//! gateway does not bind a folder of it into the guest. It copies the volume
//! in at mount time (one tar through cua-spacesd), pushes changed files back
//! every few seconds and once more when the container ends, and `reload`
//! pulls files committed since.

use crate::backend::{Backend, BackendError, Identity, VolumeEntry};
use crate::modal::volumes::MARKER;
use cua_spacesd_client::{DownloadOptions, SpacesdClient};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// How often changes in a mount are pushed.
const PUSH_EVERY: Duration = Duration::from_secs(3);

/// How long a guest may take to list a mount.
const LIST_TIMEOUT: Duration = Duration::from_secs(300);

/// The largest file Cua Volume takes from its tools (`volume_write` moves a
/// file in one message).
const MAX_FILE: u64 = 8 << 20;

/// How often the final push is tried: what it does not save is gone.
const FINAL_TRIES: u32 = 3;

/// What a file was when last in sync: size and modification time (ms).
type Known = BTreeMap<String, (u64, i64)>;

/// What a file on the host was when last in sync.
enum Host {
    /// As listed: size and modification time (ms).
    Listed(u64, u64),
    /// As pushed from here, by its SHA-256: a write does not say what time the
    /// host gave the file.
    Pushed([u8; 32]),
}

struct Mount {
    /// Where it is mounted in the guest.
    guest: String,
    /// The host-side folder (`modal-volumes/<store>[/sub]`).
    folder: String,
    read_only: bool,
    /// Guest state at the last sync.
    known: Known,
    /// Host state at the last sync, by path.
    pulled: BTreeMap<String, Host>,
    /// Guest files over [`MAX_FILE`], as they were when that was logged.
    too_large: Known,
}

pub struct VolSync {
    who: Identity,
    backend: Arc<dyn Backend>,
    client: SpacesdClient,
    driver: String,
    mounts: Mutex<Vec<Mount>>,
    task: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
}

/// Parses `find -printf '%s\t%T@\t%P\0'`: the name comes last and ends with
/// the one byte no name has, so a name with a tab or a line end is not taken
/// for another file's.
fn listing(out: &str) -> Known {
    let mut k = Known::new();
    for l in out.split('\0') {
        let mut p = l.splitn(3, '\t');
        if let (Some(size), Some(t), Some(path)) = (p.next(), p.next(), p.next())
            && let (Ok(size), Ok(t)) = (size.parse::<u64>(), t.parse::<f64>())
        {
            k.insert(path.to_string(), (size, (t * 1000.0) as i64));
        }
    }
    k
}

/// What was known and is not in the listing any more, when the listing is
/// `whole`; nothing can be said from part of one.
fn deleted(known: &Known, now: &Known, whole: bool) -> Vec<String> {
    if !whole {
        return Vec::new();
    }
    known
        .keys()
        .filter(|k| !now.contains_key(*k))
        .cloned()
        .collect()
}

/// Files under `prefix` on the host: relative path, size, modified (ms).
async fn host_files(
    backend: &Arc<dyn Backend>,
    who: &Identity,
    prefix: &str,
) -> Result<Vec<(String, u64, u64)>, BackendError> {
    let mut out = Vec::new();
    let mut queue = vec![prefix.to_string()];
    while let Some(dir) = queue.pop() {
        let entries: Vec<VolumeEntry> = backend.volume_ls(who, &dir).await?;
        for e in entries {
            let rel = e
                .path
                .strip_prefix(&format!("{prefix}/"))
                .unwrap_or(&e.path)
                .trim_end_matches('/')
                .to_string();
            if e.folder {
                queue.push(e.path.trim_end_matches('/').to_string());
            } else if e.name != MARKER {
                out.push((rel, e.size, e.modified_ms));
            }
        }
    }
    Ok(out)
}

impl VolSync {
    pub fn new(
        who: Identity,
        backend: Arc<dyn Backend>,
        client: SpacesdClient,
        driver: String,
    ) -> Arc<VolSync> {
        Arc::new(VolSync {
            who,
            backend,
            client,
            driver,
            mounts: Mutex::new(Vec::new()),
            task: std::sync::Mutex::new(None),
        })
    }

    async fn sh(&self, script: &str, args: &[&str]) -> Result<String, String> {
        let out = crate::guest::run_as(&self.client, &self.driver, "root", script, args).await?;
        if out.success() {
            Ok(out.stdout_str())
        } else {
            Err(out.stderr_str().trim().to_string())
        }
    }

    /// The guest's files under `dir`, relative path -> (size, mtime ms), and
    /// whether that is all of them: a file missing from a listing that failed
    /// halfway was not deleted.
    async fn guest_files(&self, dir: &str) -> Result<(Known, bool), String> {
        let out = tokio::time::timeout(
            LIST_TIMEOUT,
            crate::guest::run_as(
                &self.client,
                &self.driver,
                "root",
                "find \"$1\" -type f -printf '%s\\t%T@\\t%P\\0' 2>/dev/null",
                &[dir],
            ),
        )
        .await
        .map_err(|_| "listing the files took too long".to_string())??;
        Ok((listing(&out.stdout_str()), out.success()))
    }

    /// Copies host files (`paths`, relative to the mount's folder) into the
    /// guest mount in one tar, a file at a time: a volume is as large as its
    /// owner likes, and every sandbox shares this process.
    async fn copy_in(&self, m: &Mount, paths: &[String]) -> Result<(), String> {
        if paths.is_empty() {
            return Ok(());
        }
        let tmp = format!("/tmp/.cua-vol-{:016x}.tar", rand::random::<u64>());
        let mut w = crate::guestfs::Writer::begin(&self.client, &tmp, "root", &self.driver)
            .await
            .map_err(|e| e.1)?;
        let mut tar = tar::Builder::new(Vec::new());
        for rel in paths {
            let data = self
                .backend
                .volume_read(&self.who, &format!("{}/{rel}", m.folder))
                .await
                .map_err(|e| format!("reading {rel}: {e}"))?;
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_mtime(0);
            tar.append_data(&mut h, rel, data.as_slice())
                .map_err(|e| e.to_string())?;
            let part = std::mem::take(tar.get_mut());
            w.write(part.into()).await.map_err(|e| e.1)?;
        }
        let end = tar.into_inner().map_err(|e| e.to_string())?;
        w.write(end.into()).await.map_err(|e| e.1)?;
        w.finish().await.map_err(|e| e.1)?;
        self.sh(
            "set -e; mkdir -p -- \"$2\"; tar -xf \"$1\" -C \"$2\"; rm -f -- \"$1\"",
            &[&tmp, &m.guest],
        )
        .await
        .map(|_| ())
    }

    /// Mounts a volume folder at `guest` (populated from the host).
    pub async fn add(&self, guest: &str, folder: &str, read_only: bool) -> Result<(), String> {
        let files = host_files(&self.backend, &self.who, folder)
            .await
            .map_err(|e| e.to_string())?;
        let mut m = Mount {
            guest: guest.to_string(),
            folder: folder.to_string(),
            read_only,
            known: Known::new(),
            pulled: files
                .iter()
                .map(|(p, s, t)| (p.clone(), Host::Listed(*s, *t)))
                .collect(),
            too_large: Known::new(),
        };
        self.sh("mkdir -p -- \"$1\"", &[guest]).await?;
        let paths: Vec<String> = files.into_iter().map(|f| f.0).collect();
        self.copy_in(&m, &paths).await?;
        m.known = self.guest_files(guest).await?.0;
        if read_only {
            // A bind mount where the Space can make one; otherwise the files
            // are made read-only (code running as root can still change them,
            // but nothing is pushed back).
            let _ = self
                .sh(
                    "mount --bind -- \"$1\" \"$1\" 2>/dev/null && mount -o remount,ro,bind -- \"$1\" 2>/dev/null || chmod -R a-w -- \"$1\"",
                    &[guest],
                )
                .await;
        }
        self.mounts.lock().await.push(m);
        Ok(())
    }

    /// A guest file of at most [`MAX_FILE`] bytes, read as root when the driver
    /// may not.
    async fn read_guest(&self, path: &str) -> Result<Vec<u8>, String> {
        let one_more = DownloadOptions {
            length: MAX_FILE + 1,
            ..Default::default()
        };
        let mut data = Vec::new();
        let read = self.client.download_with(path, one_more, &mut data).await;
        if let Err(e) = read {
            let script = format!("head -c {} -- \"$1\"", MAX_FILE + 1);
            let out =
                crate::guest::run_as(&self.client, &self.driver, "root", &script, &[path]).await?;
            if !out.success() {
                return Err(e.to_string());
            }
            data = out.stdout;
        }
        if data.len() as u64 > MAX_FILE {
            return Err("it grew too large while it was read".into());
        }
        Ok(data)
    }

    /// Pushes what changed in the writable mounts to the host. How many
    /// changes were not saved and may be when it is tried again.
    pub async fn push(&self) -> usize {
        let mut unsaved = 0;
        let mut mounts = self.mounts.lock().await;
        for m in mounts.iter_mut().filter(|m| !m.read_only) {
            let (now, whole) = match self.guest_files(&m.guest).await {
                Ok(x) => x,
                Err(e) => {
                    tracing::warn!("compat: listing the changes of a volume: {e}");
                    unsaved += 1;
                    continue;
                }
            };
            for (rel, state) in &now {
                if m.known.get(rel) == Some(state) {
                    continue;
                }
                if state.0 > MAX_FILE {
                    if m.too_large.insert(rel.clone(), *state) != Some(*state) {
                        tracing::warn!(
                            "compat: {rel} is not saved to the volume: it has {} bytes and a file there at most {MAX_FILE}",
                            state.0
                        );
                    }
                    continue;
                }
                let data = match self.read_guest(&format!("{}/{rel}", m.guest)).await {
                    Ok(d) => d,
                    Err(e) => {
                        tracing::warn!("compat: reading {rel} for the volume: {e}");
                        unsaved += 1;
                        continue;
                    }
                };
                let key = format!("{}/{rel}", m.folder);
                let sum = Sha256::digest(&data).into();
                match self.backend.volume_write(&self.who, &key, data).await {
                    Ok(()) => {
                        m.pulled.insert(rel.clone(), Host::Pushed(sum));
                        m.known.insert(rel.clone(), *state);
                    }
                    Err(e) => {
                        tracing::warn!("compat: saving {rel} to the volume: {e}");
                        unsaved += 1;
                    }
                }
            }
            m.too_large.retain(|rel, _| now.contains_key(rel));
            for rel in deleted(&m.known, &now, whole) {
                match self
                    .backend
                    .volume_delete(&self.who, &format!("{}/{rel}", m.folder))
                    .await
                {
                    Ok(()) | Err(BackendError::NotFound(_)) => {
                        m.known.remove(&rel);
                        m.pulled.remove(&rel);
                    }
                    // Still known: the next push tries again.
                    Err(e) => {
                        tracing::warn!("compat: deleting {rel} from the volume: {e}");
                        unsaved += 1;
                    }
                }
            }
        }
        unsaved
    }

    /// Pulls what others committed since the last pull (and pushes first,
    /// so the guest's own changes are not overwritten).
    pub async fn reload(&self) -> Result<(), String> {
        self.push().await;
        let mut mounts = self.mounts.lock().await;
        for m in mounts.iter_mut() {
            let files = host_files(&self.backend, &self.who, &m.folder)
                .await
                .map_err(|e| e.to_string())?;
            let mut fresh = Vec::new();
            for (rel, size, modified) in &files {
                let same = match m.pulled.get(rel) {
                    Some(Host::Listed(s, t)) => s == size && t == modified,
                    // Someone may have committed the file again since.
                    Some(Host::Pushed(sum)) => self
                        .backend
                        .volume_read(&self.who, &format!("{}/{rel}", m.folder))
                        .await
                        .is_ok_and(|d| Sha256::digest(&d)[..] == sum[..]),
                    None => false,
                };
                if !same {
                    fresh.push(rel.clone());
                }
            }
            // The mount may be read-only: write through a remount.
            if !fresh.is_empty() {
                if m.read_only {
                    let _ = self
                        .sh("mount -o remount,rw,bind -- \"$1\"", &[&m.guest])
                        .await;
                }
                let r = self.copy_in(m, &fresh).await;
                if m.read_only {
                    let _ = self
                        .sh("mount -o remount,ro,bind -- \"$1\"", &[&m.guest])
                        .await;
                }
                r?;
            }
            let present: std::collections::BTreeSet<&String> = files.iter().map(|f| &f.0).collect();
            let removed: Vec<String> = m
                .pulled
                .keys()
                .filter(|k| !present.contains(k))
                .cloned()
                .collect();
            for rel in &removed {
                let _ = self.sh("rm -f -- \"$1/$2\"", &[&m.guest, rel]).await;
            }
            m.pulled = files
                .into_iter()
                .map(|(p, s, t)| (p, Host::Listed(s, t)))
                .collect();
            // Only what was fetched or removed here is in sync now: any other
            // change since the push above is still to be pushed.
            for rel in &removed {
                m.known.remove(rel);
            }
            if let Ok((now, _)) = self.guest_files(&m.guest).await {
                for rel in fresh {
                    if let Some(state) = now.get(&rel) {
                        m.known.insert(rel, *state);
                    }
                }
            }
        }
        Ok(())
    }

    /// Pushes in the background until [`VolSync::stop`].
    pub fn start(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        let t = tokio::spawn(async move {
            loop {
                tokio::time::sleep(PUSH_EVERY).await;
                let Some(s) = me.upgrade() else { return };
                s.push().await;
            }
        });
        *self.task.lock().expect("volsync task") = Some(t.abort_handle());
    }

    /// The final push, then no more: the guest goes next, so one that fails is
    /// tried again.
    pub async fn stop(&self) {
        if let Some(t) = self.task.lock().expect("volsync task").take() {
            t.abort();
        }
        for n in 1.. {
            let unsaved = self.push().await;
            if unsaved == 0 {
                return;
            }
            if n == FINAL_TRIES {
                tracing::warn!("compat: {unsaved} last changes of a volume were not saved");
                return;
            }
            tokio::time::sleep(Duration::from_secs(n.into())).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_listing_deletes_nothing() {
        let known = listing("1\t1.5\ta\x002\t2.0\tsub/b\0");
        assert_eq!(known["a"], (1, 1500));
        // `find` stopped before it reached sub/.
        let now = listing("1\t1.5\ta\0");
        assert_eq!(deleted(&known, &now, true), ["sub/b"]);
        assert!(deleted(&known, &now, false).is_empty());
    }

    #[test]
    fn a_name_with_a_line_end_is_one_file() {
        let k = listing("1\t1.0\tx\nother\t9\t9.0\x002\t2.0\tother\0");
        assert_eq!(k.len(), 2);
        assert_eq!(k["x\nother\t9\t9.0"], (1, 1000));
        assert_eq!(k["other"], (2, 2000));
    }
}
