// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Copy-in and copy-out of a directory tree: how an agent home reaches the
//! directory its harness reads, and comes back.
//!
//! This is deliberately not a live filesystem: harnesses keep SQLite files
//! in their homes, and SQLite over a network filesystem corrupts. A home is
//! pulled before a run starts and pushed after each turn and on stop, by
//! one writer (see [`crate::lease`]). A manifest of SHA-256s
//! (`<prefix>.cua-manifest.json`) makes a push send only what changed.
//!
//! Every write goes through a [`Session`], so access rules and the secret
//! scanner apply: a file that trips the scanner is skipped and reported,
//! the rest of the push still lands.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::backend::{Condition, ObjectMeta};
use crate::{Error, Mode, Result, Session, path, sha256_hex};

/// The manifest object's name inside a synced folder.
pub const MANIFEST_NAME: &str = ".cua-manifest.json";

/// Never synced: harness credentials, secrets, caches and noise. A pattern
/// ending in `/` matches a directory at any depth; one starting with `*`
/// matches a suffix; anything else matches a file name at any depth.
pub const DEFAULT_IGNORES: &[&str] = &[
    ".env",
    "auth.json",
    ".credentials.json",
    "credentials/",
    "vault/",
    "sessions/",
    "log/",
    "logs/",
    "cache/",
    ".cache/",
    "node_modules/",
    ".git/",
    "*.log",
    "*.sock",
];

/// Whether `rel` (a `/`-separated relative path) is excluded.
pub fn ignored(rel: &str) -> bool {
    if crate::drive::is_internal(rel) {
        return true;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let name = parts.last().copied().unwrap_or("");
    DEFAULT_IGNORES.iter().any(|p| {
        if let Some(dir) = p.strip_suffix('/') {
            parts[..parts.len().saturating_sub(1)].contains(&dir)
        } else if let Some(suffix) = p.strip_prefix('*') {
            name.ends_with(suffix)
        } else {
            name == *p
        }
    })
}

/// One file's state in the manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    pub sha256: String,
    pub size: u64,
}

/// What a synced folder holds, by relative path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub files: BTreeMap<String, FileState>,
    /// The stored object each entry of `files` was, by its content tag: a
    /// file changed on the drive since has another one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub etags: BTreeMap<String, String>,
}

impl Manifest {
    /// Whether `o`, stored as `rel`, still is what this manifest (written at
    /// `written_ms`) records.
    fn describes(&self, rel: &str, o: &ObjectMeta, written_ms: u64) -> bool {
        match (self.files.get(rel), self.etags.get(rel)) {
            (None, _) => false,
            (Some(_), Some(etag)) => *etag == o.etag,
            // Recorded before tags were: by size and time.
            (Some(s), None) => s.size == o.size && o.modified_ms <= written_ms,
        }
    }
}

/// What a push did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushReport {
    pub uploaded: Vec<String>,
    pub deleted: Vec<String>,
    pub unchanged: usize,
    /// Files kept out: `(path, why)`, the kind of secret the scanner found
    /// or what is wrong with the name.
    pub blocked: Vec<(String, String)>,
    pub bytes: u64,
    /// Every file the source holds and the drive now records: the next
    /// push's `restored`.
    #[serde(skip)]
    pub held: BTreeSet<String>,
}

/// What a pull fetched.
#[derive(Clone, Debug, Default)]
pub struct Pulled {
    /// `(relative path, bytes)` for every file that differs from `have`.
    pub files: Vec<(String, Vec<u8>)>,
    /// Relative paths in `have` the drive no longer holds.
    pub removed: Vec<String>,
    /// Every file the destination holds once `files` are written and
    /// `removed` are gone: the next push's `restored`.
    pub held: BTreeSet<String>,
    pub bytes: u64,
}

fn manifest_key(prefix: &str) -> String {
    format!("{prefix}{MANIFEST_NAME}")
}

/// The folder's manifest (empty when never pushed).
pub async fn manifest(session: &Session, prefix: &str) -> Result<Manifest> {
    Ok(dated_manifest(session, prefix).await?.0)
}

/// The folder's manifest, and when it was written (unix ms).
async fn dated_manifest(session: &Session, prefix: &str) -> Result<(Manifest, u64)> {
    let prefix = path::folder(prefix)?;
    if session.mode(&prefix)?.is_none() {
        return Err(Error::Forbidden(format!("cannot read {prefix}")));
    }
    match session
        .drive()
        .backend()
        .get(&manifest_key(&prefix), None)
        .await
    {
        Ok((b, m)) => Ok((serde_json::from_slice(&b)?, m.modified_ms)),
        Err(Error::NotFound(_)) => Ok((Manifest::default(), 0)),
        Err(e) => Err(e),
    }
}

/// Uploads `files` (the changed ones) into `prefix` and records `local`
/// (every file the source holds, with hashes) in the manifest. Files the
/// scanner blocks are left out of the manifest too, so the next push tries
/// them again.
///
/// A file missing from `local` is deleted from the drive only when it is in
/// `restored`: the files this source is known to have held (a pull's or an
/// earlier push's `held`). Absence of any other file says nothing about it,
/// so it stays, and stays recorded.
pub async fn push(
    session: &Session,
    prefix: &str,
    local: &BTreeMap<String, FileState>,
    files: Vec<(String, Vec<u8>)>,
    restored: &BTreeSet<String>,
) -> Result<PushReport> {
    let prefix = path::folder(prefix)?;
    if session.mode(&prefix)? != Some(Mode::ReadWrite) {
        return Err(Error::Forbidden(format!(
            "{} may not write {prefix}",
            session.context().principal
        )));
    }
    let before = manifest(session, &prefix).await?;
    let mut report = PushReport::default();
    let mut recorded = local.clone();
    recorded.retain(|rel, _| !ignored(rel));
    let mut batch = vec![];
    for (rel, bytes) in files {
        if ignored(&rel) {
            continue;
        }
        // A file may have changed since `local` was taken. Recorded with the
        // old hash, a source that has the old content would pass for current.
        if let Some(state) = recorded.get_mut(&rel) {
            *state = FileState {
                sha256: sha256_hex(&bytes),
                size: bytes.len() as u64,
            };
        }
        match path::check_exact(&rel) {
            Ok(()) => batch.push((format!("{prefix}{rel}"), bytes)),
            // It would land on another file's name, or on none. One such
            // name does not keep the rest out.
            Err(e) => {
                recorded.remove(&rel);
                report.blocked.push((rel, e.to_string()));
            }
        }
    }
    let (written, blocked) = session.write_many_quiet(batch).await?;
    let mut etags = before.etags;
    for m in written {
        report.bytes += m.size;
        let rel = m.key[prefix.len()..].to_string();
        etags.insert(rel.clone(), m.etag);
        report.uploaded.push(rel);
    }
    for (key, kind) in blocked {
        let rel = key[prefix.len()..].to_string();
        recorded.remove(&rel);
        report.blocked.push((rel, kind));
    }
    report.uploaded.sort();
    let mut kept = vec![];
    for (rel, state) in before.files {
        if recorded.contains_key(&rel) || report.blocked.iter().any(|(r, _)| *r == rel) {
            continue;
        }
        if !restored.contains(&rel) {
            kept.push((rel, state));
            continue;
        }
        match session
            .delete(&format!("{prefix}{rel}"), Condition::None)
            .await
        {
            Ok(()) | Err(Error::NotFound(_)) => report.deleted.push(rel),
            Err(e) => return Err(e),
        }
    }
    report.unchanged = recorded.len().saturating_sub(report.uploaded.len());
    report.held = recorded.keys().cloned().collect();
    recorded.extend(kept);
    etags.retain(|rel, _| recorded.contains_key(rel));
    let m = Manifest {
        files: recorded,
        etags,
    };
    session
        .drive()
        .backend()
        .put(
            &manifest_key(&prefix),
            serde_json::to_vec(&m)?,
            Condition::None,
        )
        .await?;
    let _ = session.drive().audit().append(
        &session.context().principal.id(),
        "sync_out",
        &prefix,
        &format!(
            "{} up, {} deleted, {} unchanged, {} blocked, {} bytes",
            report.uploaded.len(),
            report.deleted.len(),
            report.unchanged,
            report.blocked.len(),
            report.bytes
        ),
    );
    Ok(report)
}

/// Which files of `local` differ from the drive's manifest (the files to
/// send on a push).
pub fn changed(local: &BTreeMap<String, FileState>, remote: &Manifest) -> Vec<String> {
    local
        .iter()
        .filter(|(rel, s)| !ignored(rel) && remote.files.get(*rel) != Some(*s))
        .map(|(rel, _)| rel.clone())
        .collect()
}

/// Fetches every file under `prefix` that differs from `have` (what the
/// destination already holds, by hash).
pub async fn pull(
    session: &Session,
    prefix: &str,
    have: &BTreeMap<String, FileState>,
) -> Result<Pulled> {
    let prefix = path::folder(prefix)?;
    let mut out = Pulled::default();
    // Any error, `NotFound` too, is no word on what the folder holds: an empty
    // answer here deletes the destination's files.
    let objects = session.walk(&prefix).await?;
    let (m, written_ms) = dated_manifest(session, &prefix).await?;
    for o in objects {
        let rel = path::below(&o.key, &prefix).to_string();
        if ignored(&rel) {
            continue;
        }
        // Also one whose name reads as another file's.
        if let Err(e) = path::check_exact(&o.key) {
            tracing::warn!(key = %o.key, error = %e, "sync: left out a file this system cannot hold");
            continue;
        }
        out.held.insert(rel.clone());
        // Skipped only while the drive holds what the manifest says: a file
        // edited there since is not in it.
        let known = m.files.get(&rel).map(|s| s.sha256.as_str());
        if known.is_some()
            && have.get(&rel).map(|s| s.sha256.as_str()) == known
            && m.describes(&rel, &o, written_ms)
        {
            continue;
        }
        let (bytes, _) = session.read_logged(&o.key, None, false).await?;
        if have
            .get(&rel)
            .is_some_and(|s| s.sha256 == sha256_hex(&bytes))
        {
            continue;
        }
        out.bytes += bytes.len() as u64;
        out.files.push((rel, bytes));
    }
    out.removed = have
        .keys()
        .filter(|r| !out.held.contains(*r) && !ignored(r))
        .cloned()
        .collect();
    let _ = session.drive().audit().append(
        &session.context().principal.id(),
        "sync_in",
        &prefix,
        &format!("{} files, {} bytes", out.files.len(), out.bytes),
    );
    Ok(out)
}

/// Hashes every file under a local directory (relative `/` paths),
/// skipping ignored ones. Bounded by the tree.
pub fn scan_dir(dir: &Path) -> Result<BTreeMap<String, FileState>> {
    let mut out = BTreeMap::new();
    if !dir.exists() {
        return Ok(out);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            let p = entry.path();
            let rel = p
                .strip_prefix(dir)
                .map_err(|e| Error::Backend(e.to_string()))?
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if ft.is_dir() {
                if !ignored(&format!("{rel}/x")) {
                    stack.push(p);
                }
            } else if ft.is_file() && !ignored(&rel) {
                let (sha256, size) = crate::sha256_of(open_file(&p)?)?;
                out.insert(rel, FileState { sha256, size });
            }
        }
    }
    Ok(out)
}

/// Opens a file of the tree. One that was swapped for a link since it was
/// listed is refused: what it points at is not the tree's.
fn open_file(path: &Path) -> Result<File> {
    let f = cua_home::open_no_follow(path, OpenOptions::new().read(true))?;
    if !f.metadata()?.is_file() {
        return Err(Error::Invalid(format!("{} is not a file", path.display())));
    }
    Ok(f)
}

/// Whether the folders on the way to `rel` lead through a link, out of `dir`.
fn through_a_link(dir: &Path, rel: &str) -> bool {
    let mut at = dir.to_path_buf();
    let Some((folders, _)) = rel.rsplit_once('/') else {
        return false;
    };
    folders.split('/').any(|c| {
        at.push(c);
        std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_symlink())
    })
}

/// Removes `dir` if it holds nothing but empty folders.
fn remove_empty_tree(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty_tree(&entry.path())?;
        }
    }
    // Fails while anything is left in it.
    std::fs::remove_dir(dir)
}

/// Makes way for a file at `rel` in `dir`: the folders it is in, and no
/// folder of its own name. Fails when something that is not synced is there.
fn make_way(dir: &Path, rel: &str) -> std::io::Result<()> {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_dir() => remove_empty_tree(&path),
        _ => Ok(()),
    }
}

/// Whether something in `dir` other than a folder is where `rel` needs one,
/// or a folder is where `rel` goes.
fn is_blocked(dir: &Path, rel: &str) -> bool {
    let is_dir = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.is_dir());
    let mut at = dir.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(c) = parts.next() {
        at.push(c);
        let folder = parts.peek().is_some();
        if is_dir(&at).is_ok_and(|d| d != folder) {
            return true;
        }
    }
    false
}

/// Puts `bytes` at `path` whole: a crash leaves the old file or the new one,
/// and a link there is replaced, not followed. A file that was there keeps
/// its mode.
fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_file_name(format!(
        "{}tmp-{}",
        crate::drive::INTERNAL_PREFIX,
        crate::new_id()
    ));
    let write = || -> std::io::Result<()> {
        let mut f = File::create_new(&tmp)?;
        f.write_all(bytes)?;
        if let Ok(m) = std::fs::symlink_metadata(path)
            && m.is_file()
        {
            f.set_permissions(m.permissions())?;
        }
        drop(f);
        std::fs::rename(&tmp, path)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// Pushes a local directory into `prefix` (the whole flow for callers that
/// hold the tree on disk; `restored` as in [`push`]). A directory that is
/// not there is an error, never an empty tree.
pub async fn push_dir(
    session: &Session,
    prefix: &str,
    dir: &Path,
    restored: &BTreeSet<String>,
) -> Result<PushReport> {
    if !dir.is_dir() {
        return Err(Error::NotFound(format!("directory {}", dir.display())));
    }
    let local = scan_dir(dir)?;
    let remote = manifest(session, prefix).await?;
    let mut files = vec![];
    for rel in changed(&local, &remote) {
        let mut bytes = vec![];
        open_file(&dir.join(&rel))?.read_to_end(&mut bytes)?;
        files.push((rel, bytes));
    }
    push(session, prefix, &local, files, restored).await
}

/// Pulls `prefix` into a local directory: writes what differs and removes
/// what the drive no longer holds. A folder that is a link in `dir` is left
/// alone, with everything the drive has in it, and so is a file or folder that
/// is not synced and has the name of one that is.
pub async fn pull_dir(session: &Session, prefix: &str, dir: &Path) -> Result<Pulled> {
    let have = scan_dir(dir)?;
    let mut pulled = pull(session, prefix, &have).await?;
    let left_out: Vec<(String, Vec<u8>)> = pulled
        .files
        .extract_if(.., |(rel, _)| through_a_link(dir, rel))
        .collect();
    for (rel, bytes) in left_out {
        tracing::warn!(%rel, "sync: left out a file whose folder is a link here");
        // Not held: the next push must not take it for deleted.
        pulled.held.remove(&rel);
        pulled.bytes -= bytes.len() as u64;
    }
    // First: a new file may need the name of one that is gone, as its folder,
    // or as itself on a disk that ignores case.
    for rel in &pulled.removed {
        if !through_a_link(dir, rel) {
            let _ = std::fs::remove_file(dir.join(rel));
        }
    }
    for (rel, bytes) in std::mem::take(&mut pulled.files) {
        if let Err(e) = make_way(dir, &rel) {
            if !is_blocked(dir, &rel) {
                return Err(e.into());
            }
            tracing::warn!(%rel, "sync: left out a file whose name is taken here by one that is not synced");
            pulled.held.remove(&rel);
            pulled.bytes -= bytes.len() as u64;
            continue;
        }
        replace(&dir.join(&rel), &bytes)?;
        pulled.files.push((rel, bytes));
    }
    Ok(pulled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Context, Drive};

    #[test]
    fn ignore_list() {
        for yes in [
            ".env",
            "hermes/.env",
            "codex/auth.json",
            "codex/sessions/a.jsonl",
            "x/node_modules/y.js",
            "a.log",
            "openclaw/credentials/k",
            ".cua-lease",
            ".cua-foo/bar.txt",
            "a/.CUA-foo/b/c.txt",
        ] {
            assert!(ignored(yes), "{yes}");
        }
        for no in [
            "hermes/memories/MEMORY.md",
            "codex/config.toml",
            "state.db",
            "envelope.txt",
        ] {
            assert!(!ignored(no), "{no}");
        }
    }

    #[tokio::test]
    async fn round_trip_sends_only_changes_and_blocks_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(&dir.path().join("home"));
        let ada = d.session(Context::agent("ada", Some("local:w")));
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("hermes/memories")).unwrap();
        std::fs::write(src.join("hermes/memories/MEMORY.md"), "likes tea").unwrap();
        std::fs::write(src.join("hermes/state.db"), vec![7u8; 4096]).unwrap();
        std::fs::write(src.join("hermes/.env"), "OPENAI_API_KEY=x").unwrap();
        let none = BTreeSet::new();
        let r = push_dir(&ada, "agents/ada/", &src, &none).await.unwrap();
        assert_eq!(r.uploaded.len(), 2, "{r:?}");
        let r = push_dir(&ada, "agents/ada/", &src, &r.held).await.unwrap();
        assert!(r.uploaded.is_empty() && r.unchanged == 2, "{r:?}");
        std::fs::write(src.join("hermes/memories/MEMORY.md"), "likes tea and jazz").unwrap();
        std::fs::remove_file(src.join("hermes/state.db")).unwrap();
        let leak = format!("token {}{}", "ghp_", "a".repeat(36));
        std::fs::write(src.join("hermes/memories/leak.md"), leak).unwrap();
        let r = push_dir(&ada, "agents/ada/", &src, &r.held).await.unwrap();
        assert_eq!(r.uploaded, ["hermes/memories/MEMORY.md"]);
        assert_eq!(r.deleted, ["hermes/state.db"]);
        assert_eq!(
            r.blocked,
            [("hermes/memories/leak.md".into(), "GitHub token".into())]
        );
        // Restore into a fresh directory (a new Space).
        let dst = dir.path().join("dst");
        let p = pull_dir(&ada, "agents/ada/", &dst).await.unwrap();
        assert_eq!(p.files.len(), 1);
        assert_eq!(
            std::fs::read_to_string(dst.join("hermes/memories/MEMORY.md")).unwrap(),
            "likes tea and jazz"
        );
        assert!(!dst.join("hermes/.env").exists());
        // A second pull transfers nothing.
        assert!(
            pull_dir(&ada, "agents/ada/", &dst)
                .await
                .unwrap()
                .files
                .is_empty()
        );
        // Another agent cannot push into ada's home.
        let bob = d.session(Context::agent("bob", None));
        assert_eq!(
            push_dir(&bob, "agents/ada/", &src, &none)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
    }

    /// A file changed between the scan and the upload. Whoever still has the
    /// scanned content gets the uploaded one, not "nothing new".
    #[tokio::test]
    async fn a_file_that_changes_during_a_push_is_recorded_as_uploaded() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let ada = d.session(Context::agent("ada", Some("local:w")));
        let scanned = BTreeMap::from([(
            "a.md".to_string(),
            FileState {
                sha256: sha256_hex(b"old"),
                size: 3,
            },
        )]);
        let files = vec![("a.md".to_string(), b"newer".to_vec())];
        push(
            &ada,
            "agents/ada/",
            &scanned,
            files.clone(),
            &BTreeSet::new(),
        )
        .await
        .unwrap();
        let got = pull(&ada, "agents/ada/", &scanned).await.unwrap();
        assert_eq!(got.files, files);
    }

    /// Links in the local tree are the tree's own business: a pull writes
    /// neither through a linked folder nor through a linked file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pull_does_not_write_through_links() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(&dir.path().join("home"));
        let ada = d.session(Context::agent("ada", Some("local:w")));
        for f in ["sub/in.md", "leaf.md", "run.sh"] {
            ada.write(&format!("agents/ada/{f}"), b"new".to_vec(), Condition::None)
                .await
                .unwrap();
        }
        let (dst, out) = (dir.path().join("dst"), dir.path().join("out"));
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        for f in ["in.md", "leaf.md"] {
            std::fs::write(out.join(f), "mine").unwrap();
        }
        symlink(&out, dst.join("sub")).unwrap();
        symlink(out.join("leaf.md"), dst.join("leaf.md")).unwrap();
        std::fs::write(dst.join("run.sh"), "old").unwrap();
        let exec = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(dst.join("run.sh"), exec).unwrap();

        let p = pull_dir(&ada, "agents/ada/", &dst).await.unwrap();
        for f in ["in.md", "leaf.md"] {
            assert_eq!(std::fs::read(out.join(f)).unwrap(), b"mine", "{f}");
        }
        assert_eq!(std::fs::read(dst.join("leaf.md")).unwrap(), b"new");
        assert_eq!(std::fs::read(dst.join("run.sh")).unwrap(), b"new");
        let mode = std::fs::metadata(dst.join("run.sh")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o755);
        // What was left out is not deleted by the push that follows.
        push_dir(&ada, "agents/ada/", &dst, &p.held).await.unwrap();
        assert!(ada.read("agents/ada/sub/in.md", None).await.is_ok());
    }

    #[tokio::test]
    async fn a_push_deletes_only_what_its_source_held() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(&dir.path().join("home"));
        let ada = d.session(Context::agent("ada", Some("local:w")));
        let (src, none) = (dir.path().join("src"), BTreeSet::new());
        std::fs::create_dir_all(&src).unwrap();
        for f in ["a.md", "b.md"] {
            std::fs::write(src.join(f), f).unwrap();
        }
        push_dir(&ada, "agents/ada/", &src, &none).await.unwrap();
        let stored = manifest(&ada, "agents/ada/").await.unwrap();
        // A source that is not there is an error, not an empty tree.
        let e = push_dir(&ada, "agents/ada/", &dir.path().join("gone"), &none)
            .await
            .unwrap_err();
        assert_eq!(e.tag(), "not_found");
        // One that never held the files deletes none and keeps them recorded.
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let r = push_dir(&ada, "agents/ada/", &empty, &none).await.unwrap();
        assert!(r.deleted.is_empty() && r.held.is_empty(), "{r:?}");
        assert_eq!(manifest(&ada, "agents/ada/").await.unwrap(), stored);
        // One that pulled them deletes what it removed since.
        let dst = dir.path().join("dst");
        let p = pull_dir(&ada, "agents/ada/", &dst).await.unwrap();
        assert_eq!(p.held.len(), 2);
        std::fs::remove_file(dst.join("a.md")).unwrap();
        let r = push_dir(&ada, "agents/ada/", &dst, &p.held).await.unwrap();
        assert_eq!(r.deleted, ["a.md"]);
        assert!(ada.read("agents/ada/a.md", None).await.is_err());
        assert!(ada.read("agents/ada/b.md", None).await.is_ok());
    }

    /// A store that cannot say what a folder holds (its bucket is gone) is not
    /// an empty folder: nothing in the destination is deleted.
    #[tokio::test]
    async fn a_store_that_is_gone_deletes_nothing_here() {
        struct Gone(std::sync::atomic::AtomicBool, crate::shelf::Shelf);
        #[async_trait::async_trait]
        impl crate::backend::Backend for Gone {
            fn kind(&self) -> &'static str {
                "gone"
            }
            async fn put(&self, k: &str, b: Vec<u8>, c: Condition) -> Result<ObjectMeta> {
                self.1.put(k, b, c).await
            }
            async fn get(&self, k: &str, v: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
                match self.0.load(std::sync::atomic::Ordering::SeqCst) {
                    true => Err(Error::NotFound(k.into())),
                    false => self.1.get(k, v).await,
                }
            }
            async fn head(&self, k: &str) -> Result<Option<ObjectMeta>> {
                self.1.head(k).await
            }
            async fn list(&self, p: &str) -> Result<Vec<ObjectMeta>> {
                match self.0.load(std::sync::atomic::Ordering::SeqCst) {
                    true => Err(Error::NotFound("the bucket does not exist".into())),
                    false => self.1.list(p).await,
                }
            }
            async fn delete(&self, k: &str, c: Condition) -> Result<()> {
                self.1.delete(k, c).await
            }
            async fn versions(&self, k: &str) -> Result<Vec<crate::backend::VersionInfo>> {
                self.1.versions(k).await
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(Gone(false.into(), Default::default()));
        let d = Drive::new(store.clone(), dir.path().join("state"));
        let ada = d.session(Context::agent("ada", Some("local:w")));
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("MEMORY.md"), "likes tea").unwrap();
        push_dir(&ada, "agents/ada/", &home, &BTreeSet::new())
            .await
            .unwrap();
        store.0.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(pull_dir(&ada, "agents/ada/", &home).await.is_err());
        assert_eq!(
            std::fs::read_to_string(home.join("MEMORY.md")).unwrap(),
            "likes tea"
        );
    }

    /// A file edited on the drive reaches a home that still has the content
    /// of the last push; an untouched one is not fetched again.
    #[tokio::test]
    async fn a_pull_brings_a_file_edited_on_the_drive() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(&dir.path().join("home"));
        let ada = d.session(Context::agent("ada", Some("local:w")));
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("MEMORY.md"), "likes tea").unwrap();
        std::fs::write(src.join("same.md"), "as it was").unwrap();
        push_dir(&ada, "agents/ada/", &src, &BTreeSet::new())
            .await
            .unwrap();
        let p = pull_dir(&ada, "agents/ada/", &src).await.unwrap();
        assert!(p.files.is_empty(), "{p:?}");
        ada.write(
            "agents/ada/MEMORY.md",
            b"likes jam".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
        // Also after a push of something else in between.
        std::fs::write(src.join("other.md"), "new").unwrap();
        push_dir(&ada, "agents/ada/", &src, &BTreeSet::new())
            .await
            .unwrap();
        let p = pull_dir(&ada, "agents/ada/", &src).await.unwrap();
        assert_eq!(p.files.len(), 1, "{p:?}");
        assert_eq!(
            std::fs::read_to_string(src.join("MEMORY.md")).unwrap(),
            "likes jam"
        );
    }

    /// ` notes.txt` is not `notes.txt`: it is kept out, and says so.
    #[tokio::test]
    async fn a_name_with_a_space_around_it_takes_no_other_files_place() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(&dir.path().join("home"));
        let ada = d.session(Context::agent("ada", Some("local:w")));
        let state = |b: &[u8]| FileState {
            sha256: sha256_hex(b),
            size: b.len() as u64,
        };
        let files = vec![
            ("notes.txt".to_string(), b"mine".to_vec()),
            ("notes.txt ".to_string(), b"other".to_vec()),
        ];
        let local = files.iter().map(|(n, b)| (n.clone(), state(b))).collect();
        let r = push(&ada, "agents/ada/", &local, files, &BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(r.uploaded, ["notes.txt"]);
        assert_eq!(r.blocked[0].0, "notes.txt ");
        let (kept, _) = ada.read("agents/ada/notes.txt", None).await.unwrap();
        assert_eq!(kept, b"mine");
    }

    async fn put_all(s: &Session, files: &[(&str, &str)]) {
        for (rel, body) in files {
            let key = format!("agents/ada/{rel}");
            let body = body.as_bytes().to_vec();
            s.write(&key, body, Condition::None).await.unwrap();
        }
    }

    /// A file became a folder on the drive, and a folder a file.
    #[tokio::test]
    async fn a_pull_swaps_files_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(&dir.path().join("home"));
        let ada = d.session(Context::agent("ada", Some("local:w")));
        put_all(&ada, &[("one/a.md", "1"), ("two.md/b/c.md", "2")]).await;
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(dst.join("two.md/b")).unwrap();
        std::fs::write(dst.join("one"), "file").unwrap();
        std::fs::write(dst.join("two.md/b/c.md"), "2").unwrap();
        pull_dir(&ada, "agents/ada/", &dst).await.unwrap();
        assert_eq!(std::fs::read(dst.join("one/a.md")).unwrap(), b"1");

        ada.remove_tree("agents/ada/two.md/").await.unwrap();
        put_all(&ada, &[("two.md", "now a file"), ("env", "e")]).await;
        // A folder with something in it that is not synced stays.
        std::fs::create_dir_all(dst.join("env")).unwrap();
        std::fs::write(dst.join("env/.env"), "KEY=x").unwrap();
        let p = pull_dir(&ada, "agents/ada/", &dst).await.unwrap();
        assert_eq!(std::fs::read(dst.join("two.md")).unwrap(), b"now a file");
        assert_eq!(std::fs::read(dst.join("env/.env")).unwrap(), b"KEY=x");
        assert!(!p.held.contains("env") && p.files.iter().all(|(r, _)| r != "env"));
        // What was left out is not deleted by the push that follows.
        push_dir(&ada, "agents/ada/", &dst, &p.held).await.unwrap();
        assert!(ada.read("agents/ada/env", None).await.is_ok());
    }

    /// `Notes.md` was renamed `notes.md` on the drive. On a disk that ignores
    /// case both are one file, which must be there after the pull, or the next
    /// push deletes it from the drive.
    #[tokio::test]
    async fn a_pull_follows_a_rename_that_only_changes_case() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::new(
            std::sync::Arc::<crate::shelf::Shelf>::default(),
            dir.path().join("state"),
        );
        let ada = d.session(Context::agent("ada", Some("local:w")));
        put_all(&ada, &[("notes.md", "tea")]).await;
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("Notes.md"), "tea").unwrap();
        let p = pull_dir(&ada, "agents/ada/", &dst).await.unwrap();
        assert_eq!(std::fs::read(dst.join("notes.md")).unwrap(), b"tea");
        push_dir(&ada, "agents/ada/", &dst, &p.held).await.unwrap();
        assert!(ada.read("agents/ada/notes.md", None).await.is_ok());
    }

    /// Another tool stored `log.md `, which the drive reads as `log.md`.
    #[tokio::test]
    async fn a_pull_leaves_out_a_stored_name_with_a_space_around_it() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(&dir.path().join("home"));
        let ada = d.session(Context::agent("ada", Some("local:w")));
        put_all(&ada, &[("a.md", "a")]).await;
        let odd = "agents/ada/log.md ";
        let b = d.backend();
        b.put(odd, b"x".to_vec(), Condition::None).await.unwrap();
        let p = pull(&ada, "agents/ada/", &BTreeMap::new()).await.unwrap();
        assert_eq!(p.files, [("a.md".to_string(), b"a".to_vec())]);
        assert!(!p.held.contains("log.md "));
    }
}
