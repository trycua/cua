// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The backend conformance suite: the behavior every [`Backend`] must
//! share, so access checks, sync and leases work the same on the local
//! store and on S3. Run by the local backend's unit tests and by the
//! opt-in MinIO test against a real versioned bucket.

use crate::Error;
use crate::backend::{Backend, Condition};

macro_rules! check {
    ($cond:expr, $($msg:tt)+) => {
        if !$cond {
            return Err(format!($($msg)+));
        }
    };
}

/// Runs the suite under `prefix` (a fresh folder such as `conf-<id>/`).
pub async fn run(b: &dyn Backend, prefix: &str) -> Result<(), String> {
    let k = |s: &str| format!("{prefix}{s}");
    let tag = |e: Error| e.tag().to_string();

    // Create-only, compare-and-swap.
    let m1 = b
        .put(&k("a/b.txt"), b"one".to_vec(), Condition::IfNoneMatch)
        .await
        .map_err(|e| format!("create: {e}"))?;
    let again = b
        .put(&k("a/b.txt"), b"x".to_vec(), Condition::IfNoneMatch)
        .await
        .map_err(tag);
    check!(
        again == Err("precondition_failed".into()),
        "second create: {again:?}"
    );
    let m2 = b
        .put(
            &k("a/b.txt"),
            b"two".to_vec(),
            Condition::IfMatch(m1.etag.clone()),
        )
        .await
        .map_err(|e| format!("cas: {e}"))?;
    check!(m2.etag != m1.etag, "etag changes with content");
    let stale = b
        .put(
            &k("a/b.txt"),
            b"3".to_vec(),
            Condition::IfMatch(m1.etag.clone()),
        )
        .await
        .map_err(tag);
    check!(
        stale == Err("precondition_failed".into()),
        "stale cas: {stale:?}"
    );

    // A second object beside the folder. (A key and a folder of the same
    // name, `a` and `a/b.txt`, coexist on AWS S3, R2 and the local backend
    // but not on MinIO; the drive layout never needs both, so the suite
    // does not require it.)
    b.put(&k("c"), b"file c".to_vec(), Condition::None)
        .await
        .map_err(|e| format!("put c: {e}"))?;
    let (bytes, meta) = b
        .get(&k("a/b.txt"), None)
        .await
        .map_err(|e| format!("get: {e}"))?;
    check!(bytes == b"two", "current content: {bytes:?}");
    check!(meta.size == 3 && meta.etag == m2.etag, "meta: {meta:?}");
    let (old, _) = b
        .get(&k("a/b.txt"), Some(&m1.version))
        .await
        .map_err(|e| format!("get version: {e}"))?;
    check!(old == b"one", "old version: {old:?}");
    let head = b.head(&k("c")).await.map_err(|e| format!("head: {e}"))?;
    check!(head.is_some_and(|h| h.size == 6), "head c");

    // Listing is recursive, sorted and prefix-exact.
    let keys: Vec<String> = b
        .list(prefix)
        .await
        .map_err(|e| format!("list: {e}"))?
        .into_iter()
        .map(|m| m.key)
        .collect();
    check!(keys == [k("a/b.txt"), k("c")], "list: {keys:?}");
    let keys: Vec<String> = b
        .list(&k("a/"))
        .await
        .map_err(|e| format!("list a/: {e}"))?
        .into_iter()
        .map(|m| m.key)
        .collect();
    check!(keys == [k("a/b.txt")], "list a/: {keys:?}");

    // Deletes leave history.
    let wrong = b
        .delete(&k("a/b.txt"), Condition::IfMatch(m1.etag.clone()))
        .await
        .map_err(tag);
    check!(
        wrong == Err("precondition_failed".into()),
        "conditional delete: {wrong:?}"
    );
    b.delete(&k("a/b.txt"), Condition::IfMatch(m2.etag.clone()))
        .await
        .map_err(|e| format!("delete: {e}"))?;
    let gone = b
        .head(&k("a/b.txt"))
        .await
        .map_err(|e| format!("head: {e}"))?;
    check!(gone.is_none(), "deleted object still has a head");
    let missing = b.get(&k("a/b.txt"), None).await.map_err(tag);
    check!(
        missing.as_ref().err().map(String::as_str) == Some("not_found"),
        "get deleted: {:?}",
        missing.map(|_| ())
    );
    let hist = b
        .versions(&k("a/b.txt"))
        .await
        .map_err(|e| format!("versions: {e}"))?;
    check!(hist.len() == 3, "history length: {hist:?}");
    check!(hist[0].deleted, "newest is the delete marker: {hist:?}");
    check!(
        !hist.iter().any(|h| h.latest),
        "no latest after delete: {hist:?}"
    );
    check!(
        hist.iter()
            .filter(|h| !h.deleted)
            .any(|h| h.version == m2.version),
        "history has the second version"
    );
    // Restore is a put of an old version.
    let (bytes, _) = b
        .get(&k("a/b.txt"), Some(&m1.version))
        .await
        .map_err(|e| format!("get old: {e}"))?;
    b.put(&k("a/b.txt"), bytes, Condition::IfNoneMatch)
        .await
        .map_err(|e| format!("restore: {e}"))?;
    let (bytes, _) = b
        .get(&k("a/b.txt"), None)
        .await
        .map_err(|e| format!("get: {e}"))?;
    check!(bytes == b"one", "restored content");

    // Copies: one replaces, the other only creates.
    b.copy(&k("c"), &k("copy"))
        .await
        .map_err(|e| format!("copy: {e}"))?;
    let taken = b.copy_new(&k("a/b.txt"), &k("copy")).await.map_err(tag);
    check!(
        taken == Err("precondition_failed".into()),
        "copy_new over an object: {taken:?}"
    );
    b.copy_new(&k("a/b.txt"), &k("copy2"))
        .await
        .map_err(|e| format!("copy_new: {e}"))?;
    // A copy of one version takes that one, not what replaced it.
    let old = b
        .put(&k("pinned"), b"old".to_vec(), Condition::None)
        .await
        .map_err(|e| format!("put pinned: {e}"))?;
    b.put(&k("pinned"), b"new".to_vec(), Condition::None)
        .await
        .map_err(|e| format!("replace pinned: {e}"))?;
    if crate::backend::has_version_id(&old.version) {
        b.copy_version(&old, &k("pinned-copy"), Condition::None)
            .await
            .map_err(|e| format!("copy_version: {e}"))?;
        let (bytes, _) = b
            .get(&k("pinned-copy"), None)
            .await
            .map_err(|e| format!("get pinned-copy: {e}"))?;
        check!(bytes == b"old", "copy_version: {bytes:?}");
        b.delete(&k("pinned-copy"), Condition::None)
            .await
            .map_err(|e| format!("delete pinned-copy: {e}"))?;
    }
    b.delete(&k("pinned"), Condition::None)
        .await
        .map_err(|e| format!("delete pinned: {e}"))?;
    let missing = b.copy_new(&k("missing"), &k("copy3")).await.map_err(tag);
    check!(
        missing == Err("not_found".into()),
        "copy_new of nothing: {missing:?}"
    );
    for (name, want) in [("copy", &b"file c"[..]), ("copy2", b"one")] {
        let (bytes, _) = b
            .get(&k(name), None)
            .await
            .map_err(|e| format!("get {name}: {e}"))?;
        check!(bytes == want, "{name}: {bytes:?}");
        b.delete(&k(name), Condition::None)
            .await
            .map_err(|e| format!("delete {name}: {e}"))?;
    }

    // Missing things.
    let d = b.delete(&k("missing"), Condition::None).await.map_err(tag);
    check!(d == Err("not_found".into()), "delete missing: {d:?}");
    let h = b
        .head(&k("missing"))
        .await
        .map_err(|e| format!("head missing: {e}"))?;
    check!(h.is_none(), "head missing");
    let v = b.versions(&k("missing")).await.map_err(tag);
    check!(
        v.as_ref().err().map(String::as_str) == Some("not_found"),
        "versions missing"
    );

    // Clean up the current objects (history stays on a versioned store).
    for key in [k("c"), k("a/b.txt")] {
        let _ = b.delete(&key, Condition::None).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{ObjectMeta, VersionInfo};
    use crate::fs::FsBackend;

    /// The local store with only what the trait requires, so its default
    /// methods run.
    struct Defaults(FsBackend);

    #[async_trait::async_trait]
    impl Backend for Defaults {
        fn kind(&self) -> &'static str {
            "defaults"
        }
        async fn put(&self, key: &str, b: Vec<u8>, cond: Condition) -> crate::Result<ObjectMeta> {
            self.0.put(key, b, cond).await
        }
        async fn get(&self, key: &str, v: Option<&str>) -> crate::Result<(Vec<u8>, ObjectMeta)> {
            self.0.get(key, v).await
        }
        async fn head(&self, key: &str) -> crate::Result<Option<ObjectMeta>> {
            self.0.head(key).await
        }
        async fn list(&self, prefix: &str) -> crate::Result<Vec<ObjectMeta>> {
            self.0.list(prefix).await
        }
        async fn delete(&self, key: &str, cond: Condition) -> crate::Result<()> {
            self.0.delete(key, cond).await
        }
        async fn versions(&self, key: &str) -> crate::Result<Vec<VersionInfo>> {
            self.0.versions(key).await
        }
    }

    #[tokio::test]
    async fn the_local_store_and_the_default_methods_conform() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBackend::new(dir.path().join("data"));
        run(&store, "fs/").await.unwrap();
        run(&Defaults(store), "defaults/").await.unwrap();
    }
}
