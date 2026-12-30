//! A host's snapshot directory (`$CUA_HOME/snapshots`, owner-only):
//!
//! ```text
//! blobs/<sha256>        files received from other hosts, by content
//! blobs/<sha256>.ok     the blob's stamp when it was verified
//! partial/<sha256>      downloads in progress (resumed from their length)
//! manifests/<digest>    manifests this host exported or received
//! exports/<digest>      where an exported manifest's files are here
//! names/<name>          the digest of the checkpoint of that name here
//! grant.key             the key read grants are signed with
//! hash-cache.json       file hashes by path, size and time
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hash::Stamp;
use crate::{Error, FileEntry, FileSpec, Manifest, Result, placeholder, valid_sha};

/// The directory of the files that are in none of a manifest's own.
pub(crate) const TOP_DIR: &str = "files";

/// Where an exported manifest's file is on this host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exported {
    /// The file.
    pub path: PathBuf,
    /// Its stamp when it was hashed: served only while it still matches.
    pub stamp: Stamp,
}

/// Where the files of one exported manifest are, by SHA-256.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportIndex {
    /// The manifest's digest.
    pub digest: String,
    /// Files by SHA-256.
    pub files: BTreeMap<String, Exported>,
}

/// A host's snapshot directory.
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
}

fn private_dir(p: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// A file being written next to where it goes, under a name no other writer
/// uses: removed again unless it is moved there ([`TempFile::keep`]).
pub(crate) struct TempFile(PathBuf);

impl TempFile {
    /// The temporary name (`<path>.<kind>-<random>`) for `path`. The file is
    /// not made yet.
    pub(crate) fn beside(path: &Path, kind: &str) -> TempFile {
        TempFile(path.with_extension(format!("{kind}-{:08x}", rand::random::<u32>())))
    }

    /// Where to write it.
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Moves it to `path`, replacing what is there.
    pub(crate) fn keep(self, path: &Path) -> std::io::Result<()> {
        std::fs::rename(&self.0, path)
        // Moved: dropping it finds nothing to remove.
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `bytes` in an owner-only temporary file beside `path`, on disk.
fn temp_private(path: &Path, bytes: &[u8]) -> std::io::Result<TempFile> {
    use std::io::Write as _;
    let tmp = TempFile::beside(path, "tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    let mut f = o.open(tmp.path())?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(tmp)
}

/// Writes `bytes` to `path` (owner-only), atomically.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    temp_private(path, bytes)?.keep(path)
}

/// The grant key in `p`, if a whole one is there. A file of another length is
/// what a crash left of a key that was never used; one that cannot be read
/// may be a good key, so that is an error.
fn read_grant_key(p: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(p) {
        Ok(k) => Ok((k.len() == 32).then_some(k)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Opens (making it) `path`, to be locked against other processes. The lock
/// ends with the file, however its process ends.
pub(crate) fn lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

pub(crate) fn valid_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 63
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        || name.starts_with('.')
    {
        return Err(Error::Invalid(format!("bad checkpoint name {name:?}")));
    }
    Ok(())
}

/// Free bytes on the disk `path` (which exists) is on; `None` where that
/// cannot be told.
#[cfg(feature = "pull")]
pub(crate) fn free_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c` is a valid C string and `s` is written by statvfs.
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0 {
            return Some((s.f_bavail as u64).saturating_mul(s.f_frsize as u64));
        }
    }
    let _ = path;
    None
}

impl Store {
    /// The snapshot directory of cua home `home`.
    pub fn of_home(home: &Path) -> Store {
        Store {
            root: home.join("snapshots"),
        }
    }

    /// A store at `root`.
    pub fn at(root: impl Into<PathBuf>) -> Store {
        Store { root: root.into() }
    }

    /// Its directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn sub(&self, d: &str) -> Result<PathBuf> {
        let p = self.root.join(d);
        private_dir(&self.root)?;
        private_dir(&p)?;
        Ok(p)
    }

    /// Where blob `sha` is kept.
    pub fn blob_path(&self, sha: &str) -> PathBuf {
        self.root.join("blobs").join(sha)
    }

    /// Where a download of blob `sha` goes until it is verified.
    pub fn partial_path(&self, sha: &str) -> Result<PathBuf> {
        Ok(self.sub("partial")?.join(sha))
    }

    /// Whether this host has blob `sha` (of `size` bytes), verified and not
    /// changed since.
    pub fn has_blob(&self, sha: &str, size: u64) -> bool {
        if !valid_sha(sha) {
            return false;
        }
        let p = self.blob_path(sha);
        let Ok(now) = Stamp::of(&p) else {
            return false;
        };
        let ok: Option<Stamp> = std::fs::read(p.with_extension("ok"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        now.size == size && ok.as_ref() == Some(&now)
    }

    /// Checks the downloaded `partial/<sha>` against its SHA-256 and size
    /// and keeps it as a blob. A file that does not match is deleted.
    pub async fn finalize_partial(&self, sha: &str, size: u64) -> Result<()> {
        let part = self.partial_path(sha)?;
        let p2 = part.clone();
        let got = tokio::task::spawn_blocking(move || crate::hash::sha256_file(&p2))
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))??;
        let len = std::fs::metadata(&part)?.len();
        if got != sha || len != size {
            let _ = std::fs::remove_file(&part);
            return Err(Error::Corrupt(format!(
                "a copied file did not match its SHA-256 ({len} bytes, sha256 {got}, expected {sha}); it was discarded"
            )));
        }
        self.adopt(sha, &part)
    }

    /// Keeps file `path`, already verified to have SHA-256 `sha`, as a
    /// blob (moving it).
    pub fn adopt(&self, sha: &str, path: &Path) -> Result<()> {
        if !valid_sha(sha) {
            return Err(Error::Invalid(format!("bad sha256 {sha}")));
        }
        let blobs = self.sub("blobs")?;
        let dst = blobs.join(sha);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(path, &dst)?;
        let stamp = Stamp::of(&dst)?;
        write_private(&dst.with_extension("ok"), &serde_json::to_vec(&stamp)?)?;
        Ok(())
    }

    /// The key read grants of this host are signed with (made the first
    /// time, owner-only).
    pub fn grant_key(&self) -> Result<Vec<u8>> {
        static MAKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let p = self.root.join("grant.key");
        if let Some(k) = read_grant_key(&p)? {
            return Ok(k);
        }
        let _one = MAKING.lock().unwrap_or_else(|e| e.into_inner());
        private_dir(&self.root)?;
        // One process at a time: two that replace a key cut short would each
        // return their own.
        let lock = self.root.join("grant.key.lock");
        let one = lock_file(&lock)?;
        one.lock()?;
        let k = Self::make_grant_key(&p)?;
        // Whoever locks it from here on finds a whole key and makes none, so
        // the lock file has done its work.
        let _ = std::fs::remove_file(&lock);
        Ok(k)
    }

    /// Makes the key in `p` unless there is a whole one, and reads it back.
    fn make_grant_key(p: &Path) -> Result<Vec<u8>> {
        if let Some(k) = read_grant_key(p)? {
            return Ok(k);
        }
        let k: [u8; 32] = rand::random();
        // It appears whole or not at all, and the first one wins: two
        // processes that make it at once both read that one.
        let tmp = temp_private(p, &k)?;
        match std::fs::hard_link(tmp.path(), p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // An older cua makes the file first and fills it after: give
                // it a moment. One that stays short was cut off by a crash,
                // and no grant was ever signed with it: replace it.
                let mut waited = 0;
                while read_grant_key(p)?.is_none() && waited < 50 {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    waited += 1;
                }
                if read_grant_key(p)?.is_none() {
                    tracing::warn!("{} was cut short: making a new grant key", p.display());
                    tmp.keep(p)?;
                }
            }
            // A file system without hard links.
            Err(_) => tmp.keep(p)?,
        }
        read_grant_key(p)?
            .ok_or_else(|| Error::Invalid(format!("{} is not a grant key", p.display())))
    }

    /// Saves `m` (owner-only: it holds the guest token).
    pub fn save_manifest(&self, m: &Manifest) -> Result<String> {
        let d = m.digest();
        write_private(&self.sub("manifests")?.join(&d), &m.to_bytes())?;
        Ok(d)
    }

    /// The manifest of `digest`, if this host has it.
    pub fn manifest(&self, digest: &str) -> Result<Manifest> {
        if !valid_sha(digest) {
            return Err(Error::Invalid(format!("bad digest {digest}")));
        }
        let b = std::fs::read(self.root.join("manifests").join(digest))
            .map_err(|_| Error::NotFound(format!("snapshot manifest {digest}")))?;
        let m = Manifest::from_bytes(&b)?;
        if m.digest() != digest {
            return Err(Error::Corrupt(format!("manifest {digest} was changed")));
        }
        Ok(m)
    }

    /// The export index of `digest`.
    pub fn export_index(&self, digest: &str) -> Result<ExportIndex> {
        if !valid_sha(digest) {
            return Err(Error::Invalid(format!("bad digest {digest}")));
        }
        let b = std::fs::read(self.root.join("exports").join(digest))
            .map_err(|_| Error::NotFound(format!("no export of snapshot {digest} here")))?;
        Ok(serde_json::from_slice(&b)?)
    }

    /// Records that checkpoint `name` here is the manifest `digest`.
    pub fn set_name(&self, name: &str, digest: &str) -> Result<()> {
        valid_name(name)?;
        write_private(&self.sub("names")?.join(name), digest.as_bytes())?;
        Ok(())
    }

    /// Forgets checkpoint `name` (it was deleted).
    pub fn remove_name(&self, name: &str) {
        if valid_name(name).is_ok() {
            let _ = std::fs::remove_file(self.root.join("names").join(name));
        }
    }

    /// The digest of checkpoint `name` here, if it was exported or
    /// received.
    pub fn digest_of(&self, name: &str) -> Option<String> {
        valid_name(name).ok()?;
        std::fs::read_to_string(self.root.join("names").join(name))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|d| valid_sha(d))
    }

    /// Hashes a checkpoint's files and writes its manifest, export index
    /// and name. `vmm` is the runtime's state with every path replaced by
    /// the [`placeholder`] of its [`FileSpec::id`] (or directory id in
    /// `dirs`). Files are listed in the order given.
    #[allow(clippy::too_many_arguments)]
    pub async fn export(
        &self,
        name: &str,
        runtime_type: &str,
        abi: &str,
        vmm: serde_json::Value,
        record: serde_json::Value,
        dirs: Vec<String>,
        files: Vec<FileSpec>,
    ) -> Result<(Manifest, String)> {
        valid_name(name)?;
        let paths: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
        let hashed = crate::hash::hash_files(&self.root.join("hash-cache.json"), &paths).await?;
        let mut entries = Vec::with_capacity(files.len());
        let mut index = ExportIndex::default();
        for (f, (sha, stamp)) in files.iter().zip(hashed) {
            let fname = f
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| Error::Invalid(format!("{} has no file name", f.path.display())))?
                .to_string();
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::metadata(&f.path)?.permissions().mode() & 0o777
            };
            #[cfg(not(unix))]
            let mode = 0o600;
            entries.push(FileEntry {
                id: f.id.clone(),
                sha256: sha.clone(),
                size: stamp.size,
                dir: f.dir.clone(),
                name: fname,
                qcow2_backing: f.qcow2_backing.clone(),
                mode,
            });
            index.files.insert(
                sha,
                Exported {
                    path: f.path.clone(),
                    stamp,
                },
            );
        }
        let m = Manifest {
            version: crate::MANIFEST_VERSION,
            name: name.into(),
            runtime_type: runtime_type.into(),
            abi: abi.into(),
            files: entries,
            dirs,
            vmm,
            record,
        };
        m.validate()?;
        let digest = self.save_manifest(&m)?;
        index.digest = digest.clone();
        write_private(
            &self.sub("exports")?.join(&digest),
            &serde_json::to_vec(&index)?,
        )?;
        self.set_name(name, &digest)?;
        Ok((m, digest))
    }

    /// Lays out `m`'s files under `dest` (each directory id a directory,
    /// other files at the top), from the blobs this host has. A file whose
    /// qcow2 backing is rebased later is a copy; every other file is a hard
    /// link to its blob (no copy). Returns each id's path (files and
    /// directories). Every blob must be here ([`Store::has_blob`]).
    pub fn materialize(&self, m: &Manifest, dest: &Path) -> Result<BTreeMap<String, PathBuf>> {
        m.validate()?;
        private_dir(dest)?;
        let mut out = BTreeMap::new();
        for d in &m.dirs {
            let p = dest.join(d);
            private_dir(&p)?;
            out.insert(d.clone(), p);
        }
        private_dir(&dest.join(TOP_DIR))?;
        for f in &m.files {
            if !self.has_blob(&f.sha256, f.size) {
                return Err(Error::NotFound(format!(
                    "file {} ({}) of {} is not here",
                    f.id, f.name, m.name
                )));
            }
            let p = dest.join(f.place());
            let blob = self.blob_path(&f.sha256);
            let _ = std::fs::remove_file(&p);
            if f.qcow2_backing.is_some() || std::fs::hard_link(&blob, &p).is_err() {
                std::fs::copy(&blob, &p)?;
            }
            #[cfg(unix)]
            if f.qcow2_backing.is_some() {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
            }
            out.insert(f.id.clone(), p);
        }
        Ok(out)
    }
}

/// Replaces every [`placeholder`] string in `v` with the path of its id in
/// `paths` (or fails on an id it does not know).
pub fn resolve_placeholders(
    v: &mut serde_json::Value,
    paths: &BTreeMap<String, PathBuf>,
) -> Result<()> {
    match v {
        serde_json::Value::String(s) => {
            if let Some(id) = crate::placeholder_id(s) {
                let p = paths
                    .get(id)
                    .ok_or_else(|| Error::Invalid(format!("unknown snapshot file {id}")))?;
                *s = p.to_string_lossy().into_owned();
            }
        }
        serde_json::Value::Array(a) => {
            for x in a {
                resolve_placeholders(x, paths)?;
            }
        }
        serde_json::Value::Object(o) => {
            for (_, x) in o.iter_mut() {
                resolve_placeholders(x, paths)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Replaces every string in `v` that is one of `paths` (a file or
/// directory path) with its [`placeholder`]. Returns the ids replaced.
pub fn insert_placeholders(
    v: &mut serde_json::Value,
    paths: &BTreeMap<PathBuf, String>,
) -> std::collections::BTreeSet<String> {
    let mut used = std::collections::BTreeSet::new();
    fn walk(
        v: &mut serde_json::Value,
        paths: &BTreeMap<PathBuf, String>,
        used: &mut std::collections::BTreeSet<String>,
    ) {
        match v {
            serde_json::Value::String(s) => {
                if let Some(id) = paths.get(Path::new(s.as_str())) {
                    used.insert(id.clone());
                    *s = placeholder(id);
                }
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(|x| walk(x, paths, used)),
            serde_json::Value::Object(o) => o.iter_mut().for_each(|(_, x)| walk(x, paths, used)),
            _ => {}
        }
    }
    walk(v, paths, &mut used);
    used
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn export_then_materialize_on_another_store() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("mem")).unwrap();
        std::fs::write(src.join("mem/state.mig"), b"STATE").unwrap();
        std::fs::write(src.join("disk.qcow2"), b"DISK").unwrap();
        std::fs::write(src.join("base.qcow2"), b"BASE").unwrap();
        let mut vmm = serde_json::json!({
            "disk": src.join("disk.qcow2"),
            "memory": {"dir": src.join("mem")},
            "unrelated": "/not/a/snapshot/path",
        });
        let mut by_path = BTreeMap::new();
        by_path.insert(src.join("disk.qcow2"), "f1".to_string());
        by_path.insert(src.join("mem"), "d0".to_string());
        let used = insert_placeholders(&mut vmm, &by_path);
        assert_eq!(used.len(), 2);
        assert_eq!(vmm["disk"], placeholder("f1"));
        assert_eq!(vmm["unrelated"], "/not/a/snapshot/path");

        let a = Store::at(dir.path().join("a"));
        let (m, digest) = a
            .export(
                "w0",
                "qemu",
                "qemu/hvf/aarch64",
                vmm,
                serde_json::json!({"name": "w0"}),
                vec!["d0".into()],
                vec![
                    FileSpec {
                        id: "f0".into(),
                        path: src.join("mem/state.mig"),
                        dir: Some("d0".into()),
                        qcow2_backing: None,
                    },
                    FileSpec {
                        id: "f1".into(),
                        path: src.join("disk.qcow2"),
                        dir: None,
                        qcow2_backing: Some("f2".into()),
                    },
                    FileSpec {
                        id: "f2".into(),
                        path: src.join("base.qcow2"),
                        dir: None,
                        qcow2_backing: None,
                    },
                ],
            )
            .await
            .unwrap();
        assert_eq!(a.digest_of("w0").as_deref(), Some(digest.as_str()));
        assert_eq!(a.manifest(&digest).unwrap(), m);
        let idx = a.export_index(&digest).unwrap();
        assert_eq!(idx.files.len(), 3);

        // Another host receives the blobs (here: copies them in).
        let b = Store::at(dir.path().join("b"));
        for f in &m.files {
            assert!(!b.has_blob(&f.sha256, f.size));
            let part = b.partial_path(&f.sha256).unwrap();
            std::fs::copy(&idx.files[&f.sha256].path, &part).unwrap();
            b.finalize_partial(&f.sha256, f.size).await.unwrap();
            assert!(b.has_blob(&f.sha256, f.size));
        }
        let dest = dir.path().join("dest");
        let paths = b.materialize(&m, &dest).unwrap();
        assert_eq!(std::fs::read(&paths["f0"]).unwrap(), b"STATE");
        assert_eq!(paths["f0"], paths["d0"].join("state.mig"));
        assert_eq!(std::fs::read(&paths["f1"]).unwrap(), b"DISK");
        let mut v = m.vmm.clone();
        resolve_placeholders(&mut v, &paths).unwrap();
        assert_eq!(v["disk"], paths["f1"].to_string_lossy().as_ref());
        assert_eq!(v["memory"]["dir"], paths["d0"].to_string_lossy().as_ref());
        // The rebased overlay is a copy; the stream a link to its blob.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let ino = |p: &Path| std::fs::metadata(p).unwrap().ino();
            assert_eq!(ino(&paths["f0"]), ino(&b.blob_path(&m.files[0].sha256)));
            assert_ne!(ino(&paths["f1"]), ino(&b.blob_path(&m.files[1].sha256)));
        }
    }

    #[tokio::test]
    async fn a_corrupt_download_is_discarded_and_a_changed_blob_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::at(dir.path());
        let sha = crate::hash::sha256_file(&{
            let p = dir.path().join("x");
            std::fs::write(&p, b"good").unwrap();
            p
        })
        .unwrap();
        std::fs::write(s.partial_path(&sha).unwrap(), b"evil").unwrap();
        let e = s.finalize_partial(&sha, 4).await.unwrap_err();
        assert!(matches!(e, Error::Corrupt(_)), "{e}");
        assert!(!s.partial_path(&sha).unwrap().exists());
        std::fs::write(s.partial_path(&sha).unwrap(), b"good").unwrap();
        s.finalize_partial(&sha, 4).await.unwrap();
        assert!(s.has_blob(&sha, 4));
        // Written to after it was verified: not trusted any more.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(s.blob_path(&sha), b"bad!").unwrap();
        assert!(!s.has_blob(&sha, 4));
    }

    /// A crash between making the key file and writing it left it short, and
    /// no snapshot could be exported or served ever again.
    #[test]
    fn a_grant_key_cut_short_is_made_again() {
        for left in [&b""[..], &b"half a key"[..]] {
            let dir = tempfile::tempdir().unwrap();
            let s = Store::at(dir.path());
            std::fs::write(dir.path().join("grant.key"), left).unwrap();
            let k = s.grant_key().unwrap();
            assert_eq!(k.len(), 32);
            assert_eq!(s.grant_key().unwrap(), k);
        }
        // Not a file that can be read: an error, never a new key over it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("grant.key")).unwrap();
        assert!(Store::at(dir.path()).grant_key().is_err());
        assert!(dir.path().join("grant.key").is_dir());
    }

    #[test]
    fn grant_key_is_stable_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::at(dir.path().join("snap"));
        let k = s.grant_key().unwrap();
        assert_eq!(k.len(), 32);
        assert_eq!(s.grant_key().unwrap(), k);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let m = std::fs::metadata(s.root().join("grant.key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o600);
        }
        assert!(s.set_name("../x", "y").is_err());
        assert!(s.digest_of("nope").is_none());
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// A crash between making the key file and filling it used to break
    /// every export and every read of this host for good.
    #[test]
    fn a_grant_key_cut_short_by_a_crash_is_replaced() {
        for left in [&b""[..], &b"short"[..]] {
            let dir = tempfile::tempdir().unwrap();
            let s = Store::at(dir.path().join("snap"));
            private_dir(s.root()).unwrap();
            std::fs::write(s.root().join("grant.key"), left).unwrap();
            let k = s.grant_key().unwrap();
            assert_eq!(k.len(), 32);
            assert_eq!(s.grant_key().unwrap(), k);
            assert_eq!(names_in(s.root()), ["grant.key"]);
        }
    }

    #[test]
    fn grant_keys_made_at_once_are_one_key() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::at(dir.path().join("snap"));
        let keys: Vec<Vec<u8>> = std::thread::scope(|t| {
            let all: Vec<_> = (0..16)
                .map(|_| t.spawn(|| s.grant_key().unwrap()))
                .collect();
            all.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(keys.iter().all(|k| *k == keys[0]));
        assert_eq!(names_in(s.root()), ["grant.key"]);
    }

    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        // The destination is a directory: the last step, the move, fails.
        let dst = dir.path().join("x");
        std::fs::create_dir_all(dst.join("full")).unwrap();
        assert!(write_private(&dst, b"secret").is_err());
        assert_eq!(names_in(dir.path()), ["x"]);
    }
}
