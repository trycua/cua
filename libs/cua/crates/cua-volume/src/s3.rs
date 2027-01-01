// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The S3-compatible backend (AWS S3, Cloudflare R2, MinIO), through the
//! official AWS SDK for Rust.
//!
//! The bucket must have versioning on: history, restore and delete markers
//! are the bucket's own. Preconditions are S3 conditional writes
//! (`If-None-Match: *` and `If-Match: <etag>`); a conditional delete
//! compares the etag first and then deletes, which is exact on a single
//! writer and best effort under a race (S3 has no general conditional
//! delete for every provider).
//!
//! MinIO cannot hold an object and a folder of the same name (`a` and
//! `a/b`); AWS S3 and R2 can. The drive layout never needs both.
//!
//! Credentials come from a [`CredentialSource`]: static keys for MinIO or a
//! bring-your-own bucket (see [`crate::config`]).

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use aws_credential_types::Credentials;
use aws_credential_types::provider::{ProvideCredentials, error::CredentialsError, future};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::{BehaviorVersion, Region};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::primitives::ByteStream;
use serde::{Deserialize, Serialize};

use crate::backend::{Backend, Condition, ObjectMeta, VersionInfo, has_version_id};
use crate::{Error, Result, now_ms};

/// Objects listed at most by one `list` (a guard against runaway listings).
pub const MAX_LIST: usize = 200_000;

/// Where the bucket is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3Config {
    /// `https://<account>.r2.cloudflarestorage.com`, `http://127.0.0.1:9000`;
    /// `None` for AWS's own endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// `us-east-1`, `auto` (R2).
    #[serde(default = "default_region")]
    pub region: String,
    pub bucket: String,
    /// A key prefix every drive key lives under (`acct-123/`), or empty.
    #[serde(default)]
    pub root: String,
    /// Path-style addressing (MinIO and most self-hosted stores).
    #[serde(default)]
    pub path_style: bool,
}

fn default_region() -> String {
    "us-east-1".into()
}

/// One set of keys.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,
    /// Unix ms; `None` for long-lived keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<u64>,
}

impl std::fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expires_ms", &self.expires_ms)
            .finish()
    }
}

/// Where keys come from.
#[async_trait::async_trait]
pub trait CredentialSource: Send + Sync {
    /// Current keys (refreshed by the source when they near expiry).
    async fn credentials(&self) -> Result<S3Credentials>;
}

/// Fixed keys (MinIO, a bring-your-own bucket).
pub struct StaticCredentials(pub S3Credentials);

#[async_trait::async_trait]
impl CredentialSource for StaticCredentials {
    async fn credentials(&self) -> Result<S3Credentials> {
        Ok(self.0.clone())
    }
}

/// Adapts a [`CredentialSource`] to the SDK's provider (whose identity
/// cache calls it again before an expiring key lapses).
#[derive(Clone)]
struct Provider(Arc<dyn CredentialSource>);

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cua-volume credentials")
    }
}

impl ProvideCredentials for Provider {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        future::ProvideCredentials::new(async move {
            let c = self
                .0
                .credentials()
                .await
                .map_err(CredentialsError::provider_error)?;
            Ok(Credentials::new(
                c.access_key_id,
                c.secret_access_key,
                c.session_token,
                c.expires_ms
                    .map(|ms| UNIX_EPOCH + Duration::from_millis(ms)),
                "cua-volume",
            ))
        })
    }
}

/// A versioned bucket as a drive backend.
#[derive(Clone)]
pub struct S3Backend {
    client: Client,
    config: S3Config,
}

impl std::fmt::Debug for S3Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Backend")
            .field("config", &self.config)
            .finish()
    }
}

fn http_status<E, R: HttpStatus>(e: &SdkError<E, R>) -> Option<u16> {
    e.raw_response().map(HttpStatus::status_u16)
}

trait HttpStatus {
    fn status_u16(&self) -> u16;
}

impl HttpStatus for aws_sdk_s3::config::http::HttpResponse {
    fn status_u16(&self) -> u16 {
        self.status().as_u16()
    }
}

fn map_err<E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static>(
    what: &str,
    key: &str,
    e: SdkError<E, aws_sdk_s3::config::http::HttpResponse>,
) -> Error {
    let status = http_status(&e);
    let code = e.as_service_error().and_then(|s| s.code()).unwrap_or("");
    match (status, code) {
        // Not `NotFound`: that is a file that is not there, and a caller may
        // take a whole folder of those for deleted.
        (_, "NoSuchBucket") => Error::Backend(format!(
            "NoSuchBucket: the bucket does not exist ({what} {key})"
        )),
        (Some(404), _) | (_, "NoSuchKey") | (_, "NotFound") | (_, "NoSuchVersion") => {
            Error::NotFound(key.to_string())
        }
        (Some(412), _) | (_, "PreconditionFailed") => {
            Error::Precondition(format!("{key} changed or already exists"))
        }
        (Some(409), _) | (_, "ConditionalRequestConflict") => {
            Error::Precondition(format!("{key}: a concurrent write won"))
        }
        (Some(401 | 403), _) | (_, "AccessDenied") => Error::Forbidden(format!(
            "{what} {key}: access denied by the bucket{}",
            if code.is_empty() {
                String::new()
            } else {
                format!(" ({code})")
            }
        )),
        _ => Error::Backend(format!(
            "{what} {key}: {}",
            aws_sdk_s3::error::DisplayErrorContext(&e)
        )),
    }
}

fn ms(t: Option<&aws_smithy_types::DateTime>) -> u64 {
    t.and_then(|d| d.to_millis().ok())
        .map(|m| m.max(0) as u64)
        .unwrap_or(0)
}

impl S3Backend {
    /// A backend for the bucket in `config`, signing with `creds`.
    pub fn new(config: S3Config, creds: Arc<dyn CredentialSource>) -> Result<S3Backend> {
        if config.bucket.is_empty() {
            return Err(Error::Invalid("S3 bucket is empty".into()));
        }
        let mut root = config.root.trim_start_matches('/').to_string();
        if !root.is_empty() && !root.ends_with('/') {
            root.push('/');
        }
        let mut b = aws_sdk_s3::config::Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(config.region.clone()))
            .force_path_style(config.path_style)
            .credentials_provider(Provider(creds));
        if let Some(e) = &config.endpoint {
            b = b.endpoint_url(e);
        }
        Ok(S3Backend {
            client: Client::from_conf(b.build()),
            config: S3Config { root, ..config },
        })
    }

    pub fn config(&self) -> &S3Config {
        &self.config
    }

    /// The SDK client (tests create and version the bucket with it).
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Whether the bucket has versioning turned on (history, restore and
    /// conflict copies need it).
    pub async fn versioning_enabled(&self) -> Result<bool> {
        let out = self
            .client
            .get_bucket_versioning()
            .bucket(&self.config.bucket)
            .send()
            .await
            .map_err(|e| map_err("versioning", &self.config.bucket, e))?;
        Ok(matches!(
            out.status(),
            Some(aws_sdk_s3::types::BucketVersioningStatus::Enabled)
        ))
    }

    fn full(&self, key: &str) -> String {
        format!("{}{key}", self.config.root)
    }

    fn strip<'a>(&self, full: &'a str) -> &'a str {
        full.strip_prefix(self.config.root.as_str()).unwrap_or(full)
    }
}

#[async_trait::async_trait]
impl Backend for S3Backend {
    fn kind(&self) -> &'static str {
        "s3"
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, cond: Condition) -> Result<ObjectMeta> {
        let size = bytes.len() as u64;
        let mut req = self
            .client
            .put_object()
            .bucket(&self.config.bucket)
            .key(self.full(key))
            .body(ByteStream::from(bytes));
        match &cond {
            Condition::None => {}
            Condition::IfNoneMatch => req = req.if_none_match("*"),
            Condition::IfMatch(etag) => req = req.if_match(etag),
        }
        let out = req.send().await.map_err(|e| map_err("put", key, e))?;
        Ok(ObjectMeta {
            key: key.to_string(),
            size,
            etag: out.e_tag().unwrap_or_default().to_string(),
            version: out.version_id().unwrap_or_default().to_string(),
            modified_ms: now_ms(),
        })
    }

    async fn get(&self, key: &str, version: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
        let out = self
            .client
            .get_object()
            .bucket(&self.config.bucket)
            .key(self.full(key))
            .set_version_id(version.map(str::to_string))
            .send()
            .await
            .map_err(|e| map_err("get", key, e))?;
        let meta = ObjectMeta {
            key: key.to_string(),
            size: out.content_length().unwrap_or(0).max(0) as u64,
            etag: out.e_tag().unwrap_or_default().to_string(),
            version: out.version_id().unwrap_or_default().to_string(),
            modified_ms: ms(out.last_modified()),
        };
        let bytes = out
            .body
            .collect()
            .await
            .map_err(|e| Error::Backend(format!("get {key}: {e}")))?
            .into_bytes()
            .to_vec();
        Ok((
            bytes.clone(),
            ObjectMeta {
                size: bytes.len() as u64,
                ..meta
            },
        ))
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
        match self
            .client
            .head_object()
            .bucket(&self.config.bucket)
            .key(self.full(key))
            .send()
            .await
        {
            Ok(out) => Ok(Some(ObjectMeta {
                key: key.to_string(),
                size: out.content_length().unwrap_or(0).max(0) as u64,
                etag: out.e_tag().unwrap_or_default().to_string(),
                version: out.version_id().unwrap_or_default().to_string(),
                modified_ms: ms(out.last_modified()),
            })),
            Err(e) => match map_err("head", key, e) {
                Error::NotFound(_) => Ok(None),
                other => Err(other),
            },
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        let mut out = vec![];
        let mut token: Option<String> = None;
        loop {
            let page = self
                .client
                .list_objects_v2()
                .bucket(&self.config.bucket)
                .prefix(self.full(prefix))
                .set_continuation_token(token.take())
                .send()
                .await
                .map_err(|e| map_err("list", prefix, e))?;
            for o in page.contents() {
                let Some(k) = o.key() else { continue };
                out.push(ObjectMeta {
                    key: self.strip(k).to_string(),
                    size: o.size().unwrap_or(0).max(0) as u64,
                    etag: o.e_tag().unwrap_or_default().to_string(),
                    version: String::new(),
                    modified_ms: ms(o.last_modified()),
                });
            }
            if out.len() > MAX_LIST {
                return Err(Error::Backend(format!(
                    "listing {prefix} passed {MAX_LIST} objects; list a narrower folder"
                )));
            }
            match (page.is_truncated(), page.next_continuation_token()) {
                (Some(true), Some(t)) => token = Some(t.to_string()),
                _ => break,
            }
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    async fn get_range(&self, key: &str, version: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(vec![]);
        }
        let mut req = self
            .client
            .get_object()
            .bucket(&self.config.bucket)
            .key(self.full(key))
            .range(format!("bytes={}-{}", offset, offset + len - 1));
        if !version.is_empty() && version != "null" {
            req = req.version_id(version);
        }
        let out = match req.send().await {
            Ok(o) => o,
            // Past the end of the object.
            Err(e) if http_status(&e) == Some(416) => return Ok(vec![]),
            Err(e) => return Err(map_err("get_range", key, e)),
        };
        Ok(out
            .body
            .collect()
            .await
            .map_err(|e| Error::Backend(format!("get_range {key}: {e}")))?
            .into_bytes()
            .to_vec())
    }

    async fn put_file(
        &self,
        key: &str,
        file: &std::path::Path,
        cond: Condition,
    ) -> Result<ObjectMeta> {
        let size = tokio::fs::metadata(file).await?.len();
        if size <= MULTIPART_THRESHOLD {
            let body = ByteStream::from_path(file)
                .await
                .map_err(|e| Error::Backend(format!("put {key}: {e}")))?;
            let mut req = self
                .client
                .put_object()
                .bucket(&self.config.bucket)
                .key(self.full(key))
                .body(body);
            match &cond {
                Condition::None => {}
                Condition::IfNoneMatch => req = req.if_none_match("*"),
                Condition::IfMatch(etag) => req = req.if_match(etag),
            }
            let out = req.send().await.map_err(|e| map_err("put", key, e))?;
            return Ok(ObjectMeta {
                key: key.to_string(),
                size,
                etag: out.e_tag().unwrap_or_default().to_string(),
                version: out.version_id().unwrap_or_default().to_string(),
                modified_ms: now_ms(),
            });
        }
        self.multipart(key, file, size, cond).await
    }

    async fn list_dir(&self, folder: &str) -> Result<(Vec<ObjectMeta>, Vec<String>)> {
        let mut files = vec![];
        let mut folders = vec![];
        let mut token: Option<String> = None;
        loop {
            let page = self
                .client
                .list_objects_v2()
                .bucket(&self.config.bucket)
                .prefix(self.full(folder))
                .delimiter("/")
                .set_continuation_token(token.take())
                .send()
                .await
                .map_err(|e| map_err("list", folder, e))?;
            for o in page.contents() {
                let Some(k) = o.key() else { continue };
                files.push(ObjectMeta {
                    key: self.strip(k).to_string(),
                    size: o.size().unwrap_or(0).max(0) as u64,
                    etag: o.e_tag().unwrap_or_default().to_string(),
                    version: String::new(),
                    modified_ms: ms(o.last_modified()),
                });
            }
            for p in page.common_prefixes() {
                if let Some(p) = p.prefix() {
                    folders.push(self.strip(p).to_string());
                }
            }
            if files.len() + folders.len() > MAX_LIST {
                return Err(Error::Backend(format!(
                    "folder {folder} passed {MAX_LIST} entries"
                )));
            }
            match (page.is_truncated(), page.next_continuation_token()) {
                (Some(true), Some(t)) => token = Some(t.to_string()),
                _ => break,
            }
        }
        files.sort_by(|a, b| a.key.cmp(&b.key));
        folders.sort();
        Ok((files, folders))
    }

    async fn list_after(
        &self,
        prefix: &str,
        start_after: &str,
        max: usize,
    ) -> Result<Vec<ObjectMeta>> {
        let mut out = vec![];
        let mut token: Option<String> = None;
        while out.len() < max {
            let mut req = self
                .client
                .list_objects_v2()
                .bucket(&self.config.bucket)
                .prefix(self.full(prefix))
                .max_keys((max - out.len()).min(1000) as i32)
                .set_continuation_token(token.take());
            if !start_after.is_empty() {
                req = req.start_after(self.full(start_after));
            }
            let page = req.send().await.map_err(|e| map_err("list", prefix, e))?;
            for o in page.contents() {
                let Some(k) = o.key() else { continue };
                out.push(ObjectMeta {
                    key: self.strip(k).to_string(),
                    size: o.size().unwrap_or(0).max(0) as u64,
                    etag: o.e_tag().unwrap_or_default().to_string(),
                    version: String::new(),
                    modified_ms: ms(o.last_modified()),
                });
            }
            match (page.is_truncated(), page.next_continuation_token()) {
                (Some(true), Some(t)) => token = Some(t.to_string()),
                _ => break,
            }
        }
        Ok(out)
    }

    async fn copy_version(
        &self,
        src: &ObjectMeta,
        to: &str,
        cond: Condition,
    ) -> Result<ObjectMeta> {
        if cond != Condition::None {
            if src.size <= MULTIPART_THRESHOLD {
                return crate::backend::copy_through(self, src, to, cond).await;
            }
            // Too large to pass through here, and stores that predate a
            // precondition on CopyObject ignore it. Copied by parts instead,
            // the object appears whole, and only if the precondition holds
            // when the copy completes: the one [`S3Backend::put_file`] relies
            // on for a file of this size. A store without it keeps only the
            // check below, which a name taken during the copy gets past.
            if cond == Condition::IfNoneMatch && self.head(to).await?.is_some() {
                return Err(Error::Precondition(format!("{to} already exists")));
            }
            return self.multipart_copy(src, to, cond).await;
        }
        if src.size > COPY_LIMIT {
            // One CopyObject reaches 5 GiB; larger objects go part by part.
            return self.multipart_copy(src, to, cond).await;
        }
        let out = self
            .client
            .copy_object()
            .bucket(&self.config.bucket)
            .key(self.full(to))
            .copy_source(self.copy_source(src))
            .set_copy_source_if_match(copy_source_if_match(src))
            .send()
            .await
            .map_err(|e| map_err("copy", &src.key, e))?;
        Ok(ObjectMeta {
            key: to.to_string(),
            size: src.size,
            etag: out
                .copy_object_result()
                .and_then(|r| r.e_tag())
                .unwrap_or_default()
                .to_string(),
            version: out.version_id().unwrap_or_default().to_string(),
            modified_ms: now_ms(),
        })
    }

    fn remote(&self) -> bool {
        true
    }

    fn identity(&self) -> String {
        format!(
            "s3:{}/{}/{}",
            self.config.endpoint.as_deref().unwrap_or("aws"),
            self.config.bucket,
            self.config.root
        )
    }

    async fn delete(&self, key: &str, cond: Condition) -> Result<()> {
        let current = self.head(key).await?;
        match (&cond, &current) {
            (_, None) if cond != Condition::IfNoneMatch => {
                return Err(match cond {
                    Condition::IfMatch(_) => Error::Precondition(format!("{key} is gone")),
                    _ => Error::NotFound(key.to_string()),
                });
            }
            (Condition::IfMatch(want), Some(m)) if &m.etag != want => {
                return Err(Error::Precondition(format!(
                    "{key} changed since it was read"
                )));
            }
            (Condition::IfNoneMatch, Some(_)) => {
                return Err(Error::Precondition(format!("{key} already exists")));
            }
            _ => {}
        }
        self.client
            .delete_object()
            .bucket(&self.config.bucket)
            .key(self.full(key))
            .send()
            .await
            .map_err(|e| map_err("delete", key, e))?;
        Ok(())
    }

    async fn versions(&self, key: &str) -> Result<Vec<VersionInfo>> {
        let full = self.full(key);
        let mut out: Vec<VersionInfo> = vec![];
        let mut key_marker: Option<String> = None;
        let mut version_marker: Option<String> = None;
        loop {
            let page = self
                .client
                .list_object_versions()
                .bucket(&self.config.bucket)
                .prefix(&full)
                .set_key_marker(key_marker.take())
                .set_version_id_marker(version_marker.take())
                .send()
                .await
                .map_err(|e| map_err("versions", key, e))?;
            for v in page.versions() {
                if v.key() == Some(full.as_str()) {
                    out.push(VersionInfo {
                        version: v.version_id().unwrap_or_default().to_string(),
                        size: v.size().unwrap_or(0).max(0) as u64,
                        modified_ms: ms(v.last_modified()),
                        deleted: false,
                        latest: v.is_latest().unwrap_or(false),
                    });
                }
            }
            for d in page.delete_markers() {
                if d.key() == Some(full.as_str()) {
                    out.push(VersionInfo {
                        version: d.version_id().unwrap_or_default().to_string(),
                        size: 0,
                        modified_ms: ms(d.last_modified()),
                        deleted: true,
                        latest: false,
                    });
                }
            }
            if out.len() > MAX_LIST {
                break;
            }
            match (
                page.is_truncated(),
                page.next_key_marker(),
                page.next_version_id_marker(),
            ) {
                (Some(true), Some(k), v) if k <= full.as_str() => {
                    key_marker = Some(k.to_string());
                    version_marker = v.map(str::to_string);
                }
                _ => break,
            }
        }
        if out.is_empty() {
            return Err(Error::NotFound(key.to_string()));
        }
        // Newest first; the current version wins a tie on the clock.
        out.sort_by(|a, b| {
            b.modified_ms
                .cmp(&a.modified_ms)
                .then(b.latest.cmp(&a.latest))
                .then(a.deleted.cmp(&b.deleted).reverse())
        });
        Ok(out)
    }
}

/// Files larger than this go up as a multipart upload.
pub const MULTIPART_THRESHOLD: u64 = 16 * 1024 * 1024;
/// The size of one part (a 10 GiB file is 640 parts). A file too large for
/// [`MAX_PARTS`] of these goes up in larger ones.
pub const PART_SIZE: u64 = 16 * 1024 * 1024;
/// The most parts S3 takes in one multipart upload.
pub const MAX_PARTS: u64 = 10_000;
/// The largest object sent by parts, 5 TiB: what S3-compatible stores take
/// (R2 stops 5 GiB short of it; AWS itself has taken more since 2025). Its
/// parts are 525 MiB, well below S3's 5 GiB a part.
pub const MAX_OBJECT_SIZE: u64 = 5 * 1024 * 1024 * 1024 * 1024;
/// Parts in flight at once (each streams from the file; none is buffered
/// whole in memory by the drive).
pub const PART_CONCURRENCY: usize = 4;
/// The largest single CopyObject.
const COPY_LIMIT: u64 = 5 * 1024 * 1024 * 1024;
/// The size of one part of a copy, which the store moves by itself; larger
/// for an object too large for [`MAX_PARTS`] of these.
const COPY_PART: u64 = 512 * 1024 * 1024;

/// The size of each part (the last may be shorter) of an object of `size`
/// bytes: `smallest`, or the whole MiB above it that keeps the object within
/// [`MAX_PARTS`]. Every part but the last is the same size, which R2 asks
/// for. Refuses an object larger than [`MAX_OBJECT_SIZE`].
fn part_size(key: &str, size: u64, smallest: u64) -> Result<u64> {
    const MIB: u64 = 1024 * 1024;
    if size > MAX_OBJECT_SIZE {
        return Err(Error::Invalid(format!(
            "{key} is {size} bytes; the volume stores files of at most {MAX_OBJECT_SIZE} bytes (5 TiB) on S3"
        )));
    }
    Ok(size.div_ceil(MAX_PARTS).next_multiple_of(MIB).max(smallest))
}

fn urlencode_key(k: &str) -> String {
    let mut out = String::with_capacity(k.len());
    for b in k.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// What holds a copy to the content of `src` where no version id does.
fn copy_source_if_match(src: &ObjectMeta) -> Option<String> {
    (!has_version_id(&src.version) && !src.etag.is_empty()).then(|| src.etag.clone())
}

impl S3Backend {
    /// The version `src` names, as a copy request does.
    fn copy_source(&self, src: &ObjectMeta) -> String {
        let version = if has_version_id(&src.version) {
            format!("?versionId={}", src.version)
        } else {
            String::new()
        };
        let key = urlencode_key(&self.full(&src.key));
        format!("{}/{key}{version}", self.config.bucket)
    }

    /// A multipart upload of `file`, aborted on any failure so no parts are
    /// left behind. The precondition is sent with the completion (S3
    /// conditional writes cover CompleteMultipartUpload).
    async fn multipart(
        &self,
        key: &str,
        file: &std::path::Path,
        size: u64,
        cond: Condition,
    ) -> Result<ObjectMeta> {
        use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
        let part_size = part_size(key, size, PART_SIZE)?;
        let count = size.div_ceil(part_size);
        let full = self.full(key);
        let created = self
            .client
            .create_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&full)
            .send()
            .await
            .map_err(|e| map_err("put", key, e))?;
        let upload_id = created
            .upload_id()
            .ok_or_else(|| Error::Backend(format!("put {key}: no upload id")))?
            .to_string();
        let run = async {
            let sem = Arc::new(tokio::sync::Semaphore::new(PART_CONCURRENCY));
            let mut tasks = tokio::task::JoinSet::new();
            let mut done = vec![];
            for i in 0..count {
                let permit = sem
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|e| Error::Backend(e.to_string()))?;
                let (client, bucket, full, upload_id, path) = (
                    self.client.clone(),
                    self.config.bucket.clone(),
                    full.clone(),
                    upload_id.clone(),
                    file.to_path_buf(),
                );
                let offset = i * part_size;
                let len = part_size.min(size - offset);
                let key = key.to_string();
                tasks.spawn(async move {
                    let _permit = permit;
                    let body = ByteStream::read_from()
                        .path(&path)
                        .offset(offset)
                        .length(aws_sdk_s3::primitives::Length::Exact(len))
                        .build()
                        .await
                        .map_err(|e| Error::Backend(format!("put {key}: {e}")))?;
                    let out = client
                        .upload_part()
                        .bucket(bucket)
                        .key(full)
                        .upload_id(upload_id)
                        .part_number((i + 1) as i32)
                        .content_length(len as i64)
                        .body(body)
                        .send()
                        .await
                        .map_err(|e| map_err("put part", &key, e))?;
                    Ok::<_, Error>(
                        CompletedPart::builder()
                            .part_number((i + 1) as i32)
                            .set_e_tag(out.e_tag().map(str::to_string))
                            .build(),
                    )
                });
                // Keep finished parts; stop starting new ones once one failed.
                while let Some(r) = tasks.try_join_next() {
                    done.push(r.map_err(|e| Error::Backend(e.to_string()))??);
                }
            }
            while let Some(r) = tasks.join_next().await {
                done.push(r.map_err(|e| Error::Backend(e.to_string()))??);
            }
            Ok::<_, Error>(done)
        };
        let result = async {
            let mut parts = run.await?;
            parts.sort_by_key(|p| p.part_number());
            if parts.len() as u64 != count {
                return Err(Error::Backend(format!(
                    "put {key}: {} of {count} parts landed",
                    parts.len()
                )));
            }
            let mut req = self
                .client
                .complete_multipart_upload()
                .bucket(&self.config.bucket)
                .key(&full)
                .upload_id(&upload_id)
                .multipart_upload(
                    CompletedMultipartUpload::builder()
                        .set_parts(Some(parts))
                        .build(),
                );
            match &cond {
                Condition::None => {}
                Condition::IfNoneMatch => req = req.if_none_match("*"),
                Condition::IfMatch(etag) => req = req.if_match(etag),
            }
            let out = req.send().await.map_err(|e| map_err("put", key, e))?;
            Ok(ObjectMeta {
                key: key.to_string(),
                size,
                etag: out.e_tag().unwrap_or_default().to_string(),
                version: out.version_id().unwrap_or_default().to_string(),
                modified_ms: now_ms(),
            })
        }
        .await;
        if result.is_err() {
            let _ = self
                .client
                .abort_multipart_upload()
                .bucket(&self.config.bucket)
                .key(&full)
                .upload_id(&upload_id)
                .send()
                .await;
        }
        result
    }

    /// A copy by parts, inside the store. The precondition is sent with the
    /// completion, as in [`S3Backend::multipart`].
    async fn multipart_copy(
        &self,
        src: &ObjectMeta,
        to: &str,
        cond: Condition,
    ) -> Result<ObjectMeta> {
        use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
        let (source, size) = (self.copy_source(src), src.size);
        let part_size = part_size(&src.key, size, COPY_PART)?;
        let full = self.full(to);
        let created = self
            .client
            .create_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&full)
            .send()
            .await
            .map_err(|e| map_err("copy", to, e))?;
        let upload_id = created
            .upload_id()
            .ok_or_else(|| Error::Backend(format!("copy {to}: no upload id")))?
            .to_string();
        let result = async {
            let mut parts = vec![];
            for i in 0..size.div_ceil(part_size) {
                let start = i * part_size;
                let end = (start + part_size).min(size) - 1;
                let out = self
                    .client
                    .upload_part_copy()
                    .bucket(&self.config.bucket)
                    .key(&full)
                    .upload_id(&upload_id)
                    .part_number((i + 1) as i32)
                    .copy_source(&source)
                    .set_copy_source_if_match(copy_source_if_match(src))
                    .copy_source_range(format!("bytes={start}-{end}"))
                    .send()
                    .await
                    .map_err(|e| map_err("copy", to, e))?;
                parts.push(
                    CompletedPart::builder()
                        .part_number((i + 1) as i32)
                        .set_e_tag(
                            out.copy_part_result()
                                .and_then(|r| r.e_tag())
                                .map(str::to_string),
                        )
                        .build(),
                );
            }
            let mut req = self
                .client
                .complete_multipart_upload()
                .bucket(&self.config.bucket)
                .key(&full)
                .upload_id(&upload_id)
                .multipart_upload(
                    CompletedMultipartUpload::builder()
                        .set_parts(Some(parts))
                        .build(),
                );
            match &cond {
                Condition::None => {}
                Condition::IfNoneMatch => req = req.if_none_match("*"),
                Condition::IfMatch(etag) => req = req.if_match(etag),
            }
            let out = req.send().await.map_err(|e| map_err("copy", to, e))?;
            Ok(ObjectMeta {
                key: to.to_string(),
                size,
                etag: out.e_tag().unwrap_or_default().to_string(),
                version: out.version_id().unwrap_or_default().to_string(),
                modified_ms: now_ms(),
            })
        }
        .await;
        if result.is_err() {
            let _ = self
                .client
                .abort_multipart_upload()
                .bucket(&self.config.bucket)
                .key(&full)
                .upload_id(&upload_id)
                .send()
                .await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_live_under_the_root() {
        let b = S3Backend::new(
            S3Config {
                endpoint: Some("http://127.0.0.1:9".into()),
                region: "us-east-1".into(),
                bucket: "b".into(),
                root: "/acct-1".into(),
                path_style: true,
            },
            Arc::new(StaticCredentials(S3Credentials {
                access_key_id: "a".into(),
                secret_access_key: "s".into(),
                session_token: None,
                expires_ms: None,
            })),
        )
        .unwrap();
        assert_eq!(b.full("agents/ada/x"), "acct-1/agents/ada/x");
        assert_eq!(b.strip("acct-1/agents/ada/x"), "agents/ada/x");
        assert!(
            S3Backend::new(
                S3Config::default(),
                Arc::new(StaticCredentials(S3Credentials {
                    access_key_id: String::new(),
                    secret_access_key: String::new(),
                    session_token: None,
                    expires_ms: None,
                }))
            )
            .is_err()
        );
    }

    /// What goes wrong in a [`copying_bucket`].
    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        None,
        /// Another creator gets the name while the parts are sent.
        Taken,
        /// Every part is refused, so a test of a huge object moves only the
        /// first few parts.
        Parts,
    }

    /// A bucket holding `from` that answers an upload or a copy by parts.
    /// Returns its address and the requests it saw (`METHOD target bytes
    /// if-none-match`, `bytes` being what a part carries or copies).
    async fn copying_bucket(
        size: u64,
        fault: Fault,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(vec![]));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut s = BufReader::new(stream);
                    let mut lines = vec![];
                    loop {
                        let mut line = String::new();
                        if s.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        if line == "\r\n" {
                            break;
                        }
                        lines.push(line.trim_end().to_string());
                    }
                    let header = |name: &str| {
                        lines[1..].iter().find_map(|l| {
                            let (n, v) = l.split_once(": ").or_else(|| l.split_once(':'))?;
                            n.eq_ignore_ascii_case(name).then(|| v.to_string())
                        })
                    };
                    let len = header("content-length").map_or(0, |v| v.parse().unwrap());
                    let mut body = vec![0u8; len];
                    if s.read_exact(&mut body).await.is_err() {
                        // Given up on: another part was refused.
                        return;
                    }
                    let (method, target) = lines[0].split_once(' ').unwrap();
                    let target = target.rsplit_once(' ').unwrap().0;
                    let only_new = header("if-none-match").unwrap_or_default();
                    let bytes = match header("x-amz-copy-source-range") {
                        Some(range) => {
                            let (a, b) = range["bytes=".len()..].split_once('-').unwrap();
                            b.parse::<u64>().unwrap() - a.parse::<u64>().unwrap() + 1
                        }
                        None => header("x-amz-decoded-content-length")
                            .map_or(len as u64, |v| v.parse().unwrap()),
                    };
                    log.lock()
                        .unwrap()
                        .push(format!("{method} {target} {bytes} {only_new}"));
                    let xml = |b: &str| (200, b.len() as u64, b.to_string());
                    let (status, len, body) = match method {
                        "HEAD" if target.contains("/from") => (200, size, String::new()),
                        "HEAD" => (404, 0, String::new()),
                        "POST" if target.contains("uploadId") && fault == Fault::Taken => {
                            (412, 0, String::new())
                        }
                        "POST" if target.contains("uploadId") => xml(
                            "<CompleteMultipartUploadResult><ETag>e</ETag></CompleteMultipartUploadResult>",
                        ),
                        "POST" => xml(
                            "<InitiateMultipartUploadResult><UploadId>u1</UploadId></InitiateMultipartUploadResult>",
                        ),
                        "PUT" if fault == Fault::Parts => (400, 0, String::new()),
                        "PUT" => xml("<CopyPartResult><ETag>p</ETag></CopyPartResult>"),
                        _ => (204, 0, String::new()),
                    };
                    let head = format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(format!("{head}{body}").as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        (at, seen)
    }

    fn backend_at(at: String) -> S3Backend {
        S3Backend::new(
            S3Config {
                endpoint: Some(at),
                region: "us-east-1".into(),
                bucket: "b".into(),
                root: String::new(),
                path_style: true,
            },
            Arc::new(StaticCredentials(S3Credentials {
                access_key_id: "a".into(),
                secret_access_key: "s".into(),
                session_token: None,
                expires_ms: None,
            })),
        )
        .unwrap()
    }

    const GIB: u64 = 1024 * 1024 * 1024;
    const TIB: u64 = 1024 * GIB;

    /// The size of the parts in `seen`, once it is sure that the upload was
    /// dropped and never completed. Which of the parts in flight arrived
    /// before that is up to chance; none of them is the last, shorter one.
    fn refused_part(seen: &[String]) -> u64 {
        let has = |method: &str| {
            seen.iter()
                .any(|r| r.starts_with(method) && r.contains("uploadId=u1"))
        };
        assert!(has("DELETE") && !has("POST"), "{seen:?}");
        let part = seen
            .iter()
            .find(|r| r.starts_with("PUT") && r.contains("partNumber="))
            .unwrap_or_else(|| panic!("no part: {seen:?}"));
        part.split(' ').nth(2).unwrap().parse().unwrap()
    }

    /// A file of `size` bytes that takes no room on the disk.
    #[cfg(unix)]
    fn sparse(size: u64) -> tempfile::NamedTempFile {
        let f = tempfile::NamedTempFile::new().unwrap();
        f.as_file().set_len(size).unwrap();
        f
    }

    /// The default part size holds until 10,000 parts of it run out; from
    /// there the parts grow by whole MiB and always cover the object.
    #[test]
    fn parts_grow_with_the_object() {
        const MIB: u64 = 1024 * 1024;
        let full = MAX_PARTS * PART_SIZE;
        for (size, want) in [
            (PART_SIZE + 1, 16 * MIB),
            (full - 1, 16 * MIB),
            (full, 16 * MIB),
            (full + 1, 17 * MIB),
            (MAX_PARTS * 17 * MIB, 17 * MIB),
            (MAX_PARTS * 17 * MIB + 1, 18 * MIB),
            (MAX_OBJECT_SIZE, 525 * MIB),
        ] {
            assert_eq!(part_size("k", size, PART_SIZE), Ok(want), "{size}");
            let count = size.div_ceil(want);
            let last = size - (count - 1) * want;
            assert!(count <= MAX_PARTS, "{size}: {count} parts");
            assert!((1..=want).contains(&last), "{size}: last part {last}");
        }
        let copied = MAX_PARTS * COPY_PART;
        assert_eq!(part_size("k", copied, COPY_PART), Ok(COPY_PART));
        assert_eq!(part_size("k", copied + 1, COPY_PART), Ok(513 * MIB));
        for size in [MAX_OBJECT_SIZE + 1, u64::MAX] {
            let refused = part_size("big.bin", size, PART_SIZE).unwrap_err();
            assert_eq!(refused.tag(), "invalid_argument");
            let text = refused.to_string();
            assert!(text.contains("big.bin") && text.contains("5 TiB"), "{text}");
        }
    }

    /// The parts of an upload cover the file, in order and with none empty.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_upload_sends_every_byte_once() {
        for (size, want) in [
            (2 * PART_SIZE, vec![PART_SIZE, PART_SIZE]),
            (2 * PART_SIZE + 5, vec![PART_SIZE, PART_SIZE, 5]),
        ] {
            let (at, seen) = copying_bucket(0, Fault::None).await;
            let file = sparse(size);
            let sent = backend_at(at)
                .put_file("to", file.path(), Condition::None)
                .await
                .unwrap();
            assert_eq!(sent.size, size);
            let seen = seen.lock().unwrap();
            let parts: Vec<u64> = (1..=want.len())
                .map(|n| {
                    let number = format!("partNumber={n}&");
                    let mut puts = seen.iter().filter(|r| r.contains(&number));
                    let put = puts.next().unwrap_or_else(|| panic!("{seen:?}"));
                    assert!(puts.next().is_none(), "{seen:?}");
                    put.split(' ').nth(2).unwrap().parse().unwrap()
                })
                .collect();
            assert_eq!(parts, want);
            let puts = seen.iter().filter(|r| r.starts_with("PUT")).count();
            assert_eq!(puts, want.len(), "{seen:?}");
        }
    }

    /// A file past 10,000 parts of 16 MiB (156.25 GiB) goes up in larger
    /// parts, not in more of them than S3 takes.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_huge_upload_stays_within_the_part_limit() {
        for size in [10_000 * PART_SIZE, 10_000 * PART_SIZE + 1, 200 * GIB] {
            let (at, seen) = copying_bucket(0, Fault::Parts).await;
            let file = sparse(size);
            let sent = backend_at(at)
                .put_file("to", file.path(), Condition::None)
                .await;
            assert!(matches!(sent, Err(Error::Backend(_))), "{sent:?}");
            let part = refused_part(&seen.lock().unwrap());
            let parts = size.div_ceil(part);
            assert!(parts <= 10_000, "{size} bytes in {parts} parts of {part}");
        }
    }

    /// The same for a copy, whose 512 MiB parts run out before 5 TiB.
    #[tokio::test]
    async fn a_huge_copy_stays_within_the_part_limit() {
        for size in [6 * GIB, 5 * TIB] {
            let (at, seen) = copying_bucket(size, Fault::Parts).await;
            let copied = backend_at(at).copy_new("from", "to").await;
            assert!(matches!(copied, Err(Error::Backend(_))), "{copied:?}");
            let part = refused_part(&seen.lock().unwrap());
            let parts = size.div_ceil(part);
            assert!(parts <= 10_000, "{size} bytes in {parts} parts of {part}");
        }
    }

    /// An object past 5 TiB is refused before anything is sent.
    #[tokio::test]
    async fn an_object_past_the_s3_limit_is_refused_up_front() {
        let size = 5 * TIB + 1;
        let (at, seen) = copying_bucket(size, Fault::Parts).await;
        let b = backend_at(at);
        let copied = b.copy_new("from", "to").await;
        assert!(matches!(copied, Err(Error::Invalid(_))), "{copied:?}");
        #[cfg(unix)]
        {
            let file = sparse(size);
            let sent = b.put_file("to", file.path(), Condition::None).await;
            assert!(matches!(sent, Err(Error::Invalid(_))), "{sent:?}");
        }
        let seen = seen.lock().unwrap();
        assert!(seen.iter().all(|r| r.starts_with("HEAD")), "{seen:?}");
    }

    /// A copy too large to pass through here takes a free name only: the
    /// store decides when the copy completes, and nothing is at the name
    /// before that.
    #[tokio::test]
    async fn a_large_copy_only_creates() {
        for taken in [false, true] {
            let size = MULTIPART_THRESHOLD + 1;
            let fault = if taken { Fault::Taken } else { Fault::None };
            let (at, seen) = copying_bucket(size, fault).await;
            let b = backend_at(at);
            let copied = b.copy_new("from", "to").await;
            let seen = seen.lock().unwrap().clone();
            // Only the parts are written before the completion, which carries
            // the precondition.
            let puts: Vec<_> = seen.iter().filter(|r| r.starts_with("PUT")).collect();
            assert!(puts.iter().all(|r| r.contains("partNumber=")), "{seen:?}");
            assert_eq!(puts.len(), 1, "{seen:?}");
            let done: Vec<_> = seen
                .iter()
                .filter(|r| r.starts_with("POST") && r.contains("uploadId=u1"))
                .collect();
            assert!(done.len() == 1 && done[0].ends_with(" *"), "{seen:?}");
            let dropped = seen
                .iter()
                .any(|r| r.starts_with("DELETE") && r.contains("uploadId=u1"));
            assert_eq!(dropped, taken, "{seen:?}");
            match copied {
                Ok(m) => assert!(!taken && m.size == size && m.key == "to", "{m:?}"),
                Err(e) => assert!(taken && e.tag() == "precondition_failed", "{e}"),
            }
        }
    }

    /// A bucket that is gone says nothing about a file: it must not pass for
    /// a file (or a folder of them) that was deleted.
    #[test]
    fn a_missing_bucket_is_not_a_missing_file() {
        use aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Error;
        let failed = |code: &str| {
            let e = aws_smithy_types::error::ErrorMetadata::builder().code(code);
            let raw = aws_sdk_s3::config::http::HttpResponse::new(
                404.try_into().unwrap(),
                aws_smithy_types::body::SdkBody::empty(),
            );
            let e = SdkError::service_error(ListObjectsV2Error::generic(e.build()), raw);
            map_err("list", "agents/ada/", e)
        };
        let gone = failed("NoSuchBucket");
        assert!(
            matches!(&gone, Error::Backend(m) if m.contains("NoSuchBucket")),
            "{gone:?}"
        );
        assert!(matches!(failed("NoSuchKey"), Error::NotFound(_)));
    }
}
