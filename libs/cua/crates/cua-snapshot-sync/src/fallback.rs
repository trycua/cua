//! The fallback copy of snapshots, for when the host that has a snapshot
//! cannot be reached (asleep, off the LAN): in your S3 bucket, or in a
//! folder every host mounts (your Cua Volume, a NAS share). The bake host
//! publishes it once; every other host fetches the files it lacks from
//! there, resuming and verifying them like a LAN copy. Others may write to that
//! folder (a Space that mounts it, another host): a link in it is never followed.
//!
//! Layout under the prefix:
//!
//! ```text
//! blobs/<sha256>        files, by content (uploaded once)
//! manifests/<digest>    manifests
//! names/<name>          the digest of the latest published snapshot of a name
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};

use crate::pull::BlobSource;
use crate::store::Store;
use crate::{Error, Manifest, Progress, ProgressFn, Result, folder, valid_sha};

/// Bytes read per range request.
const CHUNK: u64 = 8 << 20;
/// The most a small object (a manifest, a name) may be.
const MAX_SMALL: u64 = 64 << 20;

/// A flat object store: what the fallback needs of S3 or a folder.
#[async_trait::async_trait]
pub trait ObjectStore: Send + Sync {
    /// The size of `key`, or `None`.
    async fn head(&self, key: &str) -> Result<Option<u64>>;
    /// The whole (small) object.
    async fn get(&self, key: &str) -> Result<Vec<u8>>;
    /// Bytes `[offset, offset + len)` (short at the end).
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>>;
    /// Writes a small object.
    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()>;
    /// Writes `key` from a local file without holding it in memory.
    async fn put_file(&self, key: &str, file: &Path) -> Result<()>;
    /// Removes `key`, if it is there.
    async fn delete(&self, key: &str) -> Result<()>;
}

fn too_big(key: &str, max: u64) -> Error {
    Error::Corrupt(format!("{key} is more than the {max} bytes it may be"))
}

/// A folder (a mounted Cua Volume, a NAS share): keys are relative paths.
pub struct DirStore {
    root: PathBuf,
}

impl DirStore {
    /// A store in `root` (a leading `~` is this user's home).
    pub fn new(root: &str) -> DirStore {
        let root = match root
            .strip_prefix("~/")
            .or(if root == "~" { Some("") } else { None })
        {
            Some(rest) => std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(rest),
            None => PathBuf::from(root),
        };
        DirStore { root }
    }

    /// Runs `f` on the folder and the steps of `key` in it, off the async
    /// threads (a share may be slow to answer).
    async fn at<T: Send + 'static>(
        &self,
        key: &str,
        f: impl FnOnce(&Path, &[&str]) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T> {
        if key
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(Error::Invalid(format!("bad key {key:?}")));
        }
        let (root, steps) = (self.root.clone(), key.to_string());
        let done = tokio::task::spawn_blocking(move || {
            let steps: Vec<&str> = steps.split('/').collect();
            f(&root, &steps)
        });
        done.await
            .map_err(std::io::Error::other)?
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => {
                    Error::NotFound(format!("{key} in {}", self.root.display()))
                }
                std::io::ErrorKind::InvalidInput => {
                    Error::Denied(format!("{key} in {}: {e}", self.root.display()))
                }
                _ => Error::Unavailable(format!("{}: {e}", self.root.display())),
            })
    }

    async fn open(&self, key: &str) -> Result<tokio::fs::File> {
        self.at(key, folder::open).await.map(Into::into)
    }

    /// Writes `from` to `key`: whole or not at all, also after a power cut.
    /// Owner-only, as a manifest holds the guest token and a file the memory
    /// of a guest.
    async fn write(&self, key: &str, mut from: impl tokio::io::AsyncRead + Unpin) -> Result<()> {
        let (f, pending) = self.at(key, folder::create).await?;
        let mut f = tokio::fs::File::from_std(f);
        tokio::io::copy(&mut from, &mut f).await?;
        f.flush().await?;
        f.sync_all().await?;
        drop(f);
        pending.keep()?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl ObjectStore for DirStore {
    async fn head(&self, key: &str) -> Result<Option<u64>> {
        match self.open(key).await {
            Ok(f) => Ok(Some(f.metadata().await?.len())),
            Err(Error::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let f = self.open(key).await?;
        match f.take(MAX_SMALL + 1).read_to_end(&mut out).await {
            Ok(n) if n as u64 > MAX_SMALL => Err(too_big(key, MAX_SMALL)),
            Ok(_) => Ok(out),
            Err(e) => Err(Error::Unavailable(format!("{}: {e}", self.root.display()))),
        }
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        let mut f = self.open(key).await?;
        f.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut out = Vec::with_capacity(len as usize);
        f.take(len).read_to_end(&mut out).await?;
        Ok(out)
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        self.write(key, bytes.as_slice()).await
    }

    async fn put_file(&self, key: &str, file: &Path) -> Result<()> {
        self.write(key, tokio::fs::File::open(file).await?).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        match self.at(key, folder::remove).await {
            Err(Error::NotFound(_)) => Ok(()),
            r => r,
        }
    }
}

/// Where an S3 copy lives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct S3Location {
    /// The bucket.
    pub bucket: String,
    /// Region (empty: the host's AWS default, else `us-east-1`).
    pub region: String,
    /// An S3-compatible endpoint (empty: AWS).
    pub endpoint: String,
}

/// An S3 bucket, with the host's AWS default credentials (environment,
/// profile, SSO, instance role). Needs the `s3` feature.
#[cfg(feature = "s3")]
pub struct S3Store {
    client: aws_sdk_s3::Client,
    bucket: String,
}

/// Parts of a multipart upload (S3 allows 10,000 parts of at least 5 MiB).
#[cfg(feature = "s3")]
const PART: u64 = 64 << 20;

#[cfg(feature = "s3")]
fn s3err(op: &str, key: &str, e: impl std::fmt::Display) -> Error {
    Error::Unavailable(format!("s3 {op} {key}: {e}"))
}

/// The bytes of `body`, at most `max`: an endpoint that ignores `Range`
/// answers with the whole object.
#[cfg(feature = "s3")]
async fn collect(
    mut body: aws_sdk_s3::primitives::ByteStream,
    key: &str,
    max: u64,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(b) = body.next().await {
        let b = b.map_err(|e| s3err("get", key, e))?;
        if (out.len() + b.len()) as u64 > max {
            return Err(too_big(key, max));
        }
        out.extend_from_slice(&b);
    }
    Ok(out)
}

#[cfg(feature = "s3")]
impl S3Store {
    /// The bucket at `loc`.
    pub async fn new(loc: &S3Location) -> Result<S3Store> {
        if loc.bucket.trim().is_empty() {
            return Err(Error::Invalid("the S3 fallback needs a bucket".into()));
        }
        let mut conf = aws_config::defaults(aws_config::BehaviorVersion::latest());
        if !loc.region.is_empty() {
            conf = conf.region(aws_config::Region::new(loc.region.clone()));
        }
        let conf = conf.load().await;
        let mut b = aws_sdk_s3::config::Builder::from(&conf);
        if conf.region().is_none() {
            b = b.region(aws_sdk_s3::config::Region::new("us-east-1"));
        }
        if !loc.endpoint.is_empty() {
            b = b.endpoint_url(&loc.endpoint).force_path_style(true);
        }
        Ok(S3Store {
            client: aws_sdk_s3::Client::from_conf(b.build()),
            bucket: loc.bucket.clone(),
        })
    }
}

#[cfg(feature = "s3")]
#[async_trait::async_trait]
impl ObjectStore for S3Store {
    async fn head(&self, key: &str) -> Result<Option<u64>> {
        match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(o) => Ok(Some(o.content_length().unwrap_or(0).max(0) as u64)),
            Err(e) => {
                if e.as_service_error().is_some_and(|s| s.is_not_found()) {
                    Ok(None)
                } else {
                    Err(s3err(
                        "head",
                        key,
                        aws_sdk_s3::error::DisplayErrorContext(e),
                    ))
                }
            }
        }
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>> {
        let o = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| {
                if e.as_service_error().is_some_and(|s| s.is_no_such_key()) {
                    Error::NotFound(format!("s3://{}/{key}", self.bucket))
                } else {
                    s3err("get", key, aws_sdk_s3::error::DisplayErrorContext(e))
                }
            })?;
        collect(o.body, key, MAX_SMALL).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(vec![]);
        }
        let o = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .range(format!("bytes={offset}-{}", offset + len - 1))
            .send()
            .await
            .map_err(|e| s3err("get", key, aws_sdk_s3::error::DisplayErrorContext(e)))?;
        collect(o.body, key, len).await
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(bytes.into())
            .send()
            .await
            .map_err(|e| s3err("put", key, aws_sdk_s3::error::DisplayErrorContext(e)))?;
        Ok(())
    }

    async fn put_file(&self, key: &str, file: &Path) -> Result<()> {
        use aws_sdk_s3::primitives::ByteStream;
        use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
        let size = tokio::fs::metadata(file).await?.len();
        if size <= PART {
            let body = ByteStream::from_path(file)
                .await
                .map_err(|e| s3err("put", key, e))?;
            self.client
                .put_object()
                .bucket(&self.bucket)
                .key(key)
                .body(body)
                .send()
                .await
                .map_err(|e| s3err("put", key, aws_sdk_s3::error::DisplayErrorContext(e)))?;
            return Ok(());
        }
        let up = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| s3err("upload", key, aws_sdk_s3::error::DisplayErrorContext(e)))?;
        let id = up.upload_id().unwrap_or_default().to_string();
        let result: Result<()> = async {
            let mut parts = Vec::new();
            let mut offset = 0u64;
            let mut n = 1i32;
            while offset < size {
                let len = PART.min(size - offset);
                let body = ByteStream::read_from()
                    .path(file)
                    .offset(offset)
                    .length(aws_sdk_s3::primitives::Length::Exact(len))
                    .build()
                    .await
                    .map_err(|e| s3err("upload", key, e))?;
                let p = self
                    .client
                    .upload_part()
                    .bucket(&self.bucket)
                    .key(key)
                    .upload_id(&id)
                    .part_number(n)
                    .body(body)
                    .send()
                    .await
                    .map_err(|e| s3err("upload", key, aws_sdk_s3::error::DisplayErrorContext(e)))?;
                parts.push(
                    CompletedPart::builder()
                        .part_number(n)
                        .set_e_tag(p.e_tag().map(str::to_string))
                        .build(),
                );
                offset += len;
                n += 1;
            }
            self.client
                .complete_multipart_upload()
                .bucket(&self.bucket)
                .key(key)
                .upload_id(&id)
                .multipart_upload(
                    CompletedMultipartUpload::builder()
                        .set_parts(Some(parts))
                        .build(),
                )
                .send()
                .await
                .map_err(|e| s3err("upload", key, aws_sdk_s3::error::DisplayErrorContext(e)))?;
            Ok(())
        }
        .await;
        // Parts of an upload that is neither completed nor aborted stay in
        // the bucket, unseen and billed.
        if result.is_err()
            && let Err(e) = self
                .client
                .abort_multipart_upload()
                .bucket(&self.bucket)
                .key(key)
                .upload_id(&id)
                .send()
                .await
        {
            tracing::warn!(
                "s3: the parts of a failed upload of {key} may be left in the bucket: {}",
                aws_sdk_s3::error::DisplayErrorContext(e)
            );
        }
        result
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| s3err("delete", key, aws_sdk_s3::error::DisplayErrorContext(e)))?;
        Ok(())
    }
}

/// The fallback store: an [`ObjectStore`] and a key prefix.
pub struct FallbackStore {
    store: Arc<dyn ObjectStore>,
    prefix: String,
    label: String,
}

fn norm_prefix(p: &str) -> String {
    let p = p.trim().trim_start_matches('/');
    if p.is_empty() || p.ends_with('/') {
        p.to_string()
    } else {
        format!("{p}/")
    }
}

impl FallbackStore {
    /// A store over `store` under `prefix`, reported as `label`.
    pub fn new(store: Arc<dyn ObjectStore>, prefix: &str, label: &str) -> FallbackStore {
        FallbackStore {
            store,
            prefix: norm_prefix(prefix),
            label: label.into(),
        }
    }

    /// A folder every host mounts (`~` is the home), reported as `volume`.
    pub fn dir(path: &str) -> FallbackStore {
        FallbackStore::new(Arc::new(DirStore::new(path)), "", "volume")
    }

    /// An S3 bucket under `prefix`, reported as `s3`.
    #[cfg(feature = "s3")]
    pub async fn s3(loc: &S3Location, prefix: &str) -> Result<FallbackStore> {
        Ok(FallbackStore::new(
            Arc::new(S3Store::new(loc).await?),
            prefix,
            "s3",
        ))
    }

    /// This build has no S3 support: says so, so a request that names a
    /// bucket fails with a clear error instead of being ignored.
    #[cfg(not(feature = "s3"))]
    pub async fn s3(_loc: &S3Location, _prefix: &str) -> Result<FallbackStore> {
        Err(Error::Unavailable(
            "this build doesn't include AWS (S3) support".into(),
        ))
    }

    fn blob_key(&self, sha: &str) -> String {
        format!("{}blobs/{sha}", self.prefix)
    }

    /// Uploads `m`'s files (from where this host's export index says they
    /// are) that are not there yet, then its manifest and its name. Returns
    /// the bytes uploaded.
    pub async fn publish(
        &self,
        store: &Store,
        m: &Manifest,
        progress: Option<ProgressFn>,
    ) -> Result<u64> {
        let digest = m.digest();
        let index = store.export_index(&digest)?;
        let mut todo = Vec::new();
        let mut reused = 0;
        for (sha, size) in m.blobs() {
            match self.store.head(&self.blob_key(&sha)).await? {
                Some(s) if s == size => reused += size,
                _ => todo.push((sha, size)),
            }
        }
        let total: u64 = todo.iter().map(|(_, s)| *s).sum();
        let report = |done: u64, fin: bool| {
            if let Some(p) = &progress {
                p(Progress {
                    name: m.name.clone(),
                    digest: digest.clone(),
                    from: self.label.clone(),
                    bytes_done: done,
                    bytes_total: total,
                    bytes_reused: reused,
                    done: fin,
                    verified: fin,
                });
            }
        };
        report(0, false);
        let mut done = 0;
        for (sha, size) in todo {
            let file = index
                .files
                .get(&sha)
                .ok_or_else(|| Error::NotFound(format!("file {sha} of {}", m.name)))?;
            let unchanged = || match crate::hash::Stamp::of(&file.path) {
                Ok(s) if s == file.stamp => Ok(()),
                Ok(_) => Err(Error::Corrupt(format!(
                    "{} changed since it was exported; export it again",
                    file.path.display()
                ))),
                Err(e) => Err(e.into()),
            };
            unchanged()?;
            let key = self.blob_key(&sha);
            self.store.put_file(&key, &file.path).await?;
            if let Err(e) = unchanged() {
                // Changed under the upload. Left there, a copy of the right
                // size would count as this file for every later publish.
                self.store.delete(&key).await?;
                return Err(e);
            }
            done += size;
            report(done, false);
        }
        self.store
            .put(&format!("{}manifests/{digest}", self.prefix), m.to_bytes())
            .await?;
        self.store
            .put(
                &format!("{}names/{}", self.prefix, m.name),
                digest.clone().into_bytes(),
            )
            .await?;
        report(done, true);
        Ok(done)
    }

    /// The latest manifest published under `name`, which is the name it
    /// carries too.
    pub async fn manifest_by_name(&self, name: &str) -> Result<Manifest> {
        crate::store::valid_name(name)?;
        let d = self
            .store
            .get(&format!("{}names/{name}", self.prefix))
            .await?;
        let digest = String::from_utf8_lossy(&d).trim().to_string();
        if !valid_sha(&digest) {
            return Err(Error::Corrupt(format!("names/{name} is not a digest")));
        }
        let b = self
            .store
            .get(&format!("{}manifests/{digest}", self.prefix))
            .await?;
        let m = Manifest::from_bytes(&b)?;
        if m.digest() != digest {
            return Err(Error::Corrupt(format!(
                "manifest {digest} does not match its digest"
            )));
        }
        if m.name != name {
            return Err(Error::Corrupt(format!(
                "names/{name} is the manifest of another snapshot, {}",
                m.name
            )));
        }
        Ok(m)
    }
}

#[async_trait::async_trait]
impl BlobSource for FallbackStore {
    fn label(&self) -> String {
        self.label.clone()
    }

    async fn fetch(
        &self,
        sha: &str,
        size: u64,
        partial: &Path,
        on_bytes: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<()> {
        let key = self.blob_key(sha);
        let have_size = self
            .store
            .head(&key)
            .await?
            .ok_or_else(|| Error::NotFound(format!("{}: no {key}", self.label)))?;
        if have_size != size {
            return Err(Error::Corrupt(format!(
                "{}: {key} is {have_size} bytes, not {size}",
                self.label
            )));
        }
        let mut have = tokio::fs::metadata(partial)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        if have > size {
            tokio::fs::remove_file(partial).await?;
            have = 0;
        }
        let mut o = tokio::fs::OpenOptions::new();
        o.create(true).append(true);
        #[cfg(unix)]
        o.mode(0o600);
        let mut f = o.open(partial).await?;
        while have < size {
            let n = CHUNK.min(size - have);
            let b = self.store.get_range(&key, have, n).await?;
            if b.is_empty() {
                return Err(Error::Unavailable(format!(
                    "{}: {key} ended early",
                    self.label
                )));
            }
            if b.len() as u64 > n {
                return Err(too_big(&key, size));
            }
            f.write_all(&b).await?;
            have += b.len() as u64;
            on_bytes(b.len() as u64);
        }
        f.flush().await?;
        f.sync_all().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FileSpec;

    /// Published to a shared folder, a snapshot is pulled on another host
    /// with no LAN source, by name.
    #[tokio::test]
    async fn publish_then_pull_by_name_from_a_shared_folder() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a"), vec![1u8; (CHUNK as usize) + 123]).unwrap();
        std::fs::write(src.join("b"), b"small").unwrap();
        let a = Store::at(dir.path().join("a"));
        let (m, digest) = a
            .export(
                "w0",
                "qemu",
                "abi",
                serde_json::json!({}),
                serde_json::json!({}),
                vec![],
                vec![
                    FileSpec {
                        id: "f0".into(),
                        path: src.join("a"),
                        dir: None,
                        qcow2_backing: None,
                    },
                    FileSpec {
                        id: "f1".into(),
                        path: src.join("b"),
                        dir: None,
                        qcow2_backing: None,
                    },
                ],
            )
            .await
            .unwrap();
        let vol = FallbackStore::dir(dir.path().join("volume/snapshots").to_str().unwrap());
        let up = vol.publish(&a, &m, None).await.unwrap();
        assert_eq!(up, m.size());
        // Published again: nothing uploaded.
        assert_eq!(vol.publish(&a, &m, None).await.unwrap(), 0);
        let got = vol.manifest_by_name("w0").await.unwrap();
        assert_eq!(got.digest(), digest);
        let b = Store::at(dir.path().join("b"));
        let r = crate::pull::pull(&b, &got, vec![Arc::new(vol)], None)
            .await
            .unwrap();
        assert_eq!(r.bytes_done, m.size());
        assert!(r.from.values().all(|f| f == "volume"));
        for f in &m.files {
            assert!(b.has_blob(&f.sha256, f.size));
        }
    }

    /// A copy that fails takes its (many gigabytes of) temporary file along.
    #[tokio::test]
    async fn a_failed_copy_leaves_nothing_in_the_shared_folder() {
        let dir = tempfile::tempdir().unwrap();
        let vol = dir.path().join("vol");
        let d = DirStore::new(vol.to_str().unwrap());
        let file = dir.path().join("file");
        std::fs::write(&file, b"bytes").unwrap();
        // The destination is a directory: the last step, the move, fails.
        std::fs::create_dir_all(vol.join("blobs/x/full")).unwrap();
        assert!(d.put_file("blobs/x", &file).await.is_err());
        assert!(d.put("blobs/x", b"bytes".to_vec()).await.is_err());
        let left: Vec<_> = std::fs::read_dir(vol.join("blobs"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["x"]);
        // One that works still arrives.
        d.put_file("blobs/y", &file).await.unwrap();
        assert_eq!(d.get("blobs/y").await.unwrap(), b"bytes");
    }

    /// S3 keeps (and bills) the parts of an upload until it is completed or
    /// aborted: one whose completion is refused is aborted.
    #[tokio::test]
    async fn an_upload_that_cannot_be_completed_is_aborted() {
        use axum::response::IntoResponse as _;
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let log = seen.clone();
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let log = log.clone();
            async move {
                let q = req.uri().query().unwrap_or_default().to_string();
                let method = req.method().to_string();
                let _ = axum::body::to_bytes(req.into_body(), usize::MAX).await;
                let begins = method == "POST" && !q.contains("uploadId=");
                let step = match method.as_str() {
                    "POST" if begins => "create",
                    "PUT" => "part",
                    "POST" => "complete",
                    "DELETE" if q.contains("uploadId=up-1") => "abort",
                    _ => "other",
                };
                log.lock().unwrap().push(step.to_string());
                match step {
                    "create" => "<InitiateMultipartUploadResult><Bucket>b</Bucket><Key>k</Key>\
                                 <UploadId>up-1</UploadId></InitiateMultipartUploadResult>"
                        .into_response(),
                    "part" => [("etag", "\"e\"")].into_response(),
                    "complete" => (
                        axum::http::StatusCode::BAD_REQUEST,
                        "<Error><Code>InvalidPart</Code><Message>no</Message></Error>",
                    )
                        .into_response(),
                    _ => axum::http::StatusCode::NO_CONTENT.into_response(),
                }
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let conf = aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "id", "secret", None, None, "test",
            ))
            .endpoint_url(format!("http://{addr}"))
            .force_path_style(true)
            .build();
        let s3 = S3Store {
            client: aws_sdk_s3::Client::from_conf(conf),
            bucket: "b".into(),
        };
        // Sparse, and one byte too large for a single request.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big");
        std::fs::File::create(&file)
            .unwrap()
            .set_len(PART + 1)
            .unwrap();
        let e = s3.put_file("k", &file).await.unwrap_err();
        assert!(e.to_string().contains("InvalidPart"), "{e}");
        assert_eq!(
            *seen.lock().unwrap(),
            ["create", "part", "part", "complete", "abort"]
        );
    }

    /// A folder that does something else than asked, once each.
    struct Odd {
        dir: DirStore,
        /// Answers a range with this many bytes.
        range: Option<usize>,
        /// A file written to while it is uploaded.
        touch: Option<PathBuf>,
    }

    #[async_trait::async_trait]
    impl ObjectStore for Odd {
        async fn head(&self, key: &str) -> Result<Option<u64>> {
            self.dir.head(key).await
        }
        async fn get(&self, key: &str) -> Result<Vec<u8>> {
            self.dir.get(key).await
        }
        async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
            match self.range {
                Some(n) => Ok(vec![0; n]),
                None => self.dir.get_range(key, offset, len).await,
            }
        }
        async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
            self.dir.put(key, bytes).await
        }
        async fn put_file(&self, key: &str, file: &Path) -> Result<()> {
            if let Some(p) = &self.touch {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                std::fs::write(p, b"SMALL")?;
            }
            self.dir.put_file(key, file).await
        }
        async fn delete(&self, key: &str) -> Result<()> {
            self.dir.delete(key).await
        }
    }

    async fn small_export(dir: &Path) -> (Store, Manifest) {
        std::fs::write(dir.join("f"), b"small").unwrap();
        let a = Store::at(dir.join("a"));
        let f = FileSpec {
            id: "f0".into(),
            path: dir.join("f"),
            dir: None,
            qcow2_backing: None,
        };
        let v = serde_json::json!({});
        let m = a.export("w0", "qemu", "abi", v.clone(), v, vec![], vec![f]);
        let m = m.await.unwrap().0;
        (a, m)
    }

    /// A store that ignores the range asked for does not fill the disk.
    #[tokio::test]
    async fn a_range_answer_longer_than_asked_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let (a, m) = small_export(d.path()).await;
        let vol = |range| {
            let dir = DirStore::new(d.path().join("vol").to_str().unwrap());
            let touch = None;
            FallbackStore::new(Arc::new(Odd { dir, range, touch }), "", "odd")
        };
        vol(None).publish(&a, &m, None).await.unwrap();
        let partial = d.path().join("partial");
        let e = vol(Some(1 << 20))
            .fetch(&m.files[0].sha256, 5, &partial, &|_| ())
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Corrupt(_)), "{e}");
        assert!(std::fs::metadata(&partial).unwrap().len() <= 5);
    }

    /// A file that changes while it is uploaded leaves no copy that later
    /// publishes would take for it.
    #[tokio::test]
    async fn a_file_that_changes_under_the_upload_is_not_left_there() {
        let d = tempfile::tempdir().unwrap();
        let (a, m) = small_export(d.path()).await;
        let vol = |touch| {
            let dir = DirStore::new(d.path().join("vol").to_str().unwrap());
            let range = None;
            FallbackStore::new(Arc::new(Odd { dir, range, touch }), "", "odd")
        };
        let e = vol(Some(d.path().join("f")))
            .publish(&a, &m, None)
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Corrupt(_)), "{e}");
        // Exported and published again, it can be pulled.
        let (a, m) = small_export(d.path()).await;
        vol(None).publish(&a, &m, None).await.unwrap();
        let b = Store::at(d.path().join("b"));
        crate::pull::pull(&b, &m, vec![Arc::new(vol(None))], None)
            .await
            .unwrap();
    }

    /// The manifest holds the guest token: nobody else on the host reads it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shared_folder_copy_is_owner_only_and_leaves_no_scraps() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let (a, m) = small_export(d.path()).await;
        let root = d.path().join("vol");
        let vol = FallbackStore::dir(root.to_str().unwrap());
        vol.publish(&a, &m, None).await.unwrap();
        for f in [
            format!("manifests/{}", m.digest()),
            format!("blobs/{}", m.files[0].sha256),
        ] {
            let mode = std::fs::metadata(root.join(&f))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{f}");
        }
        // A write that fails (here: a directory is in its place).
        std::fs::create_dir_all(root.join("names/x/y")).unwrap();
        let dir = DirStore::new(root.to_str().unwrap());
        assert!(dir.put("names/x", b"z".to_vec()).await.is_err());
        let left: Vec<_> = std::fs::read_dir(root.join("names"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().contains("part-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// The store is shared: a name in it that leads to another snapshot does
    /// not have that one restored in its place.
    #[tokio::test]
    async fn a_name_that_leads_to_another_snapshot_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let (a, m) = small_export(d.path()).await;
        let root = d.path().join("vol");
        let vol = FallbackStore::dir(root.to_str().unwrap());
        vol.publish(&a, &m, None).await.unwrap();
        std::fs::copy(root.join("names/w0"), root.join("names/w1")).unwrap();
        let e = vol.manifest_by_name("w1").await.unwrap_err();
        assert!(matches!(e, Error::Corrupt(_)), "{e}");
        assert_eq!(vol.manifest_by_name("w0").await.unwrap(), m);
    }

    /// A name is one part of a key, never a path to another object.
    #[tokio::test]
    async fn a_name_that_is_a_path_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let (a, m) = small_export(d.path()).await;
        let root = d.path().join("vol");
        let vol = FallbackStore::dir(root.to_str().unwrap());
        vol.publish(&a, &m, None).await.unwrap();
        std::fs::create_dir(root.join("names/sub")).unwrap();
        std::fs::copy(root.join("names/w0"), root.join("names/sub/w0")).unwrap();
        for name in ["sub/w0", "sub\\w0", "", ".w0"] {
            let e = vol.manifest_by_name(name).await.unwrap_err();
            assert!(matches!(e, Error::Invalid(_)), "{name:?}: {e}");
        }
    }

    #[tokio::test]
    async fn missing_names_bad_keys_and_buckets() {
        let dir = tempfile::tempdir().unwrap();
        let vol = FallbackStore::dir(dir.path().to_str().unwrap());
        assert!(matches!(
            vol.manifest_by_name("nope").await,
            Err(Error::NotFound(_))
        ));
        let d = DirStore::new(dir.path().to_str().unwrap());
        assert!(matches!(
            d.get("../etc/passwd").await,
            Err(Error::Invalid(_))
        ));
        assert!(matches!(d.get("a//b").await, Err(Error::Invalid(_))));
        assert_eq!(
            DirStore::new("~/x").root,
            PathBuf::from(std::env::var("HOME").unwrap()).join("x")
        );
        assert!(matches!(
            S3Store::new(&S3Location::default()).await,
            Err(Error::Invalid(_))
        ));
    }

    /// Whoever can write to the shared folder (a Space that mounts it) cannot
    /// have this host read its own files through a link there, nor say what
    /// is in them.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_in_the_shared_folder_is_not_read() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let (a, m) = small_export(d.path()).await;
        let (root, host) = (d.path().join("vol"), d.path().join("host"));
        let vol = FallbackStore::dir(root.to_str().unwrap());
        vol.publish(&a, &m, None).await.unwrap();
        // The host's own file, as long as the blob it stands in for.
        std::fs::create_dir(&host).unwrap();
        std::fs::write(host.join("key"), b"s3cr!").unwrap();
        let sha = &m.files[0].sha256;
        let blob = root.join("blobs").join(sha);
        std::fs::remove_file(&blob).unwrap();
        symlink(host.join("key"), &blob).unwrap();
        let partial = d.path().join("partial");
        let e = vol.fetch(sha, 5, &partial, &|_| ()).await.unwrap_err();
        assert!(matches!(e, Error::Denied(_)), "{e}");
        assert!(!partial.exists(), "the host's file was copied");
        // Nor through a link in a directory's place.
        std::fs::remove_file(&blob).unwrap();
        std::fs::remove_dir(root.join("blobs")).unwrap();
        std::fs::write(host.join(sha), b"s3cr!").unwrap();
        symlink(&host, root.join("blobs")).unwrap();
        let e = vol.fetch(sha, 5, &partial, &|_| ()).await.unwrap_err();
        assert!(matches!(e, Error::Denied(_)), "{e}");
        assert!(!partial.exists(), "the host's file was copied");
        // The folder itself may be one.
        symlink(&root, d.path().join("mounted")).unwrap();
        let vol = FallbackStore::dir(d.path().join("mounted").to_str().unwrap());
        assert_eq!(vol.manifest_by_name("w0").await.unwrap(), m);
    }

    /// Publishing never writes outside the shared folder.
    #[cfg(unix)]
    #[tokio::test]
    async fn publishing_does_not_follow_a_link_out_of_the_shared_folder() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let (a, m) = small_export(d.path()).await;
        let (root, host) = (d.path().join("vol"), d.path().join("host"));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&host).unwrap();
        let vol = FallbackStore::dir(root.to_str().unwrap());
        for dir in ["blobs", "manifests", "names"] {
            symlink(&host, root.join(dir)).unwrap();
            let e = vol.publish(&a, &m, None).await.unwrap_err();
            assert!(matches!(e, Error::Denied(_)), "{dir}: {e}");
            let wrote = std::fs::read_dir(&host).unwrap().count();
            assert_eq!(wrote, 0, "{dir}: written outside the folder");
            std::fs::remove_file(root.join(dir)).unwrap();
        }
        // A link in a file's place is replaced, not written through.
        std::fs::write(host.join("key"), b"private").unwrap();
        std::fs::create_dir_all(root.join("names")).unwrap();
        symlink(host.join("key"), root.join("names/w0")).unwrap();
        vol.publish(&a, &m, None).await.unwrap();
        assert_eq!(std::fs::read(host.join("key")).unwrap(), b"private");
        assert_eq!(vol.manifest_by_name("w0").await.unwrap(), m);
    }

    /// A pipe left in a file's place has no writer: a pull does not wait for
    /// one for ever.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pipe_in_the_shared_folder_does_not_hold_a_pull() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("names")).unwrap();
        let pipe = d.path().join("names/w0");
        let c = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: a C string, for the length of the call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let vol = FallbackStore::dir(d.path().to_str().unwrap());
        let second = std::time::Duration::from_secs(1);
        let r = tokio::time::timeout(second, vol.manifest_by_name("w0")).await;
        // A writer that comes and goes lets a reader still waiting end.
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe);
        let e = r.expect("it waits for a writer").unwrap_err();
        assert!(matches!(e, Error::Denied(_)), "{e}");
    }
}
