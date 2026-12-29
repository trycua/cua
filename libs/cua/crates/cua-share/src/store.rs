//! The daemon's share records: a 0600 JSON file, rewritten atomically, so
//! shares outlive the CLI process that made them and the daemon's restarts.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::{Access, Share, now_ms};
use crate::{Error, Result};

#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    shares: Vec<Share>,
}

#[derive(Default)]
struct Records {
    shares: Vec<Share>,
    /// The file still lists shares that were removed (a save failed): the
    /// next change, or the next sweep, saves it.
    unsaved: bool,
}

/// All shares, in memory and on disk.
pub struct ShareStore {
    path: PathBuf,
    records: Mutex<Records>,
    /// Told when shares are removed.
    removed: tokio::sync::watch::Sender<()>,
}

/// Constant-time equality of two byte strings of any length.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

impl ShareStore {
    /// Opens (creating the directory if needed) the store at `path`. A
    /// missing file is an empty store; an unreadable one is an error rather
    /// than silently dropping every share.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let shares = match std::fs::read(&path) {
            Ok(raw) => {
                serde_json::from_slice::<File>(&raw)
                    .map_err(|e| Error::Store(format!("{}: {e}", path.display())))?
                    .shares
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(Error::Store(format!("{}: {e}", path.display()))),
        };
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        Ok(Self {
            path,
            records: Mutex::new(Records {
                shares,
                unsaved: false,
            }),
            removed: tokio::sync::watch::Sender::new(()),
        })
    }

    /// The file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn save(&self, shares: &[Share]) -> Result<()> {
        let raw = serde_json::to_vec_pretty(&File {
            shares: shares.to_vec(),
        })
        .map_err(|e| Error::Store(e.to_string()))?;
        write_private(&self.path, &raw)
    }

    /// Adds a share.
    pub fn add(&self, share: Share) -> Result<()> {
        let mut g = self.records.lock().expect("shares");
        g.shares.push(share);
        if let Err(e) = self.save(&g.shares) {
            g.shares.pop();
            return Err(e);
        }
        g.unsaved = false;
        Ok(())
    }

    /// Every share.
    pub fn list(&self) -> Vec<Share> {
        self.records.lock().expect("shares").shares.clone()
    }

    /// The private or team share whose key is `key`.
    pub fn by_key(&self, key: &str) -> Option<Share> {
        self.records
            .lock()
            .expect("shares")
            .shares
            .iter()
            .find(|s| !s.is_public() && ct_eq(s.key.as_bytes(), key.as_bytes()))
            .cloned()
    }

    /// The public share whose token is `token` (every share is compared, in
    /// constant time per share, so a near miss costs the same as a miss).
    pub fn by_token(&self, token: &str) -> Option<Share> {
        let g = self.records.lock().expect("shares");
        let mut found = None;
        for s in g.shares.iter().filter(|s| s.access == Access::Public) {
            if ct_eq(s.key.as_bytes(), token.as_bytes()) {
                found = Some(s.clone());
            }
        }
        found
    }

    /// The share with this handle.
    pub fn by_handle(&self, handle: &str) -> Option<Share> {
        self.records
            .lock()
            .expect("shares")
            .shares
            .iter()
            .find(|s| s.handle == handle)
            .cloned()
    }

    /// Removes the shares `pred` selects, returning them. They end at once,
    /// whether or not the file can be written: a full disk must not keep a
    /// stopped share open. A save that failed is tried again on the next
    /// call, so the daemon's sweep brings the file up to date.
    pub fn remove_where(&self, pred: impl Fn(&Share) -> bool) -> Vec<Share> {
        let mut g = self.records.lock().expect("shares");
        let (gone, keep): (Vec<_>, Vec<_>) = g.shares.iter().cloned().partition(|s| pred(s));
        if !gone.is_empty() {
            g.shares = keep;
            g.unsaved = true;
            self.removed.send_replace(());
        }
        if g.unsaved {
            match self.save(&g.shares) {
                Ok(()) => g.unsaved = false,
                Err(e) => {
                    tracing::warn!(error = %e, "ended shares are not saved yet (tried again)")
                }
            }
        }
        gone
    }

    /// Resolves once the share with this handle is removed or has expired.
    pub(crate) async fn ended(&self, handle: &str) {
        let mut removed = self.removed.subscribe();
        loop {
            let now = now_ms();
            let left = match self.by_handle(handle) {
                Some(s) if !s.expired(now) => s.expires_ms.map(|e| e - now),
                _ => return,
            };
            // Looked at again within a minute: the clock may be set, and it
            // runs on while the computer sleeps.
            let expiry = async {
                match left {
                    Some(ms) => tokio::time::sleep(Duration::from_millis(ms.min(60_000))).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = removed.changed() => {}
                () = expiry => {}
            }
        }
    }

    /// Removes shares that ended at `now_ms`.
    pub fn purge_expired(&self, now_ms: u64) -> Vec<Share> {
        self.remove_where(|s| s.expired(now_ms))
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes `data` to `path` through a new 0600 temp file and a rename.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    Ok(cua_home::write_private(path, data)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Owner, Target};

    fn share(handle: &str, key: &str, access: Access) -> Share {
        Share {
            handle: handle.into(),
            key: key.into(),
            name: None,
            target: Target::Port { port: 3000 },
            access,
            owner: Owner {
                account: "a".into(),
                email: None,
            },
            teams: vec![],
            created_ms: 1,
            expires_ms: None,
            url: "https://x".into(),
            tcp: None,
            origin: None,
            waiting: None,
        }
    }

    #[test]
    fn persists_and_looks_up_by_kind() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("share").join("shares.json");
        let s = ShareStore::open(&p).unwrap();
        s.add(share("share-1", "aaaa", Access::Private)).unwrap();
        s.add(share("share-2", "bbbb", Access::Public)).unwrap();
        // A private key is never found as a public token and the reverse.
        assert!(s.by_key("aaaa").is_some() && s.by_token("aaaa").is_none());
        assert!(s.by_token("bbbb").is_some() && s.by_key("bbbb").is_none());
        let again = ShareStore::open(&p).unwrap();
        assert_eq!(again.list().len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let gone = again.remove_where(|s| s.handle == "share-1");
        assert_eq!(gone.len(), 1);
        assert_eq!(ShareStore::open(&p).unwrap().list().len(), 1);
    }

    #[test]
    fn expiry_purges() {
        let dir = tempfile::tempdir().unwrap();
        let s = ShareStore::open(dir.path().join("s.json")).unwrap();
        let mut a = share("share-1", "aaaa", Access::Public);
        a.expires_ms = Some(100);
        s.add(a).unwrap();
        s.add(share("share-2", "bbbb", Access::Private)).unwrap();
        assert!(s.purge_expired(99).is_empty());
        assert_eq!(s.purge_expired(100).len(), 1);
        assert_eq!(s.list().len(), 1);
    }

    #[test]
    fn corrupt_store_is_an_error_not_an_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.json");
        std::fs::write(&p, "{not json").unwrap();
        assert!(ShareStore::open(&p).is_err());
    }

    #[test]
    fn constant_time_eq_handles_lengths() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(!ct_eq(b"", b"a"));
        // A length that differs by a multiple of 256 is still a difference.
        let mut padded = b"abc".to_vec();
        padded.resize(3 + 256, 0);
        assert!(!ct_eq(b"abc", &padded));
    }

    #[cfg(unix)]
    #[test]
    fn saving_never_writes_through_what_is_at_a_temporary_name() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("shares.json");
        let s = ShareStore::open(&p).unwrap();
        // A file others can read, where the temporary one used to be.
        let elsewhere = dir.path().join("elsewhere");
        std::fs::write(&elsewhere, "mine").unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.path().join("shares.tmp")).unwrap();
        s.add(share("share-1", "secret-token", Access::Public))
            .unwrap();
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"mine");
        let meta = std::fs::symlink_metadata(&p).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }
}

#[cfg(all(test, unix))]
mod unsaved_tests {
    use super::*;
    use crate::model::{Owner, Target};

    #[test]
    fn a_stopped_share_ends_even_when_the_file_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("share");
        let path = home.join("shares.json");
        let s = ShareStore::open(&path).unwrap();
        s.add(Share {
            handle: "share-1".into(),
            key: "token".into(),
            name: None,
            target: Target::Port { port: 3000 },
            access: Access::Public,
            owner: Owner::default(),
            teams: vec![],
            created_ms: 1,
            expires_ms: None,
            url: String::new(),
            tcp: None,
            origin: None,
            waiting: None,
        })
        .unwrap();
        // The directory is replaced by a file: nothing can be saved.
        let away = dir.path().join("away");
        std::fs::rename(&home, &away).unwrap();
        std::fs::write(&home, b"").unwrap();
        let _ = s.remove_where(|o| o.handle == "share-1");
        assert!(s.by_token("token").is_none(), "it ended");
        // Writable again: the next sweep saves it, though nothing expired.
        std::fs::remove_file(&home).unwrap();
        std::fs::rename(&away, &home).unwrap();
        let _ = s.purge_expired(0);
        assert!(ShareStore::open(&path).unwrap().list().is_empty());
    }
}
