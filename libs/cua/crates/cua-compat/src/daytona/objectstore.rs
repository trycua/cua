//! The object storage Daytona's `Image` builder uploads build contexts to.
//!
//! `ObjectStorageApi.get_push_access()` (`GET /object-storage/push-access`)
//! hands the SDK S3 credentials and an endpoint; both SDKs then `HEAD` or
//! list `<org>/<hash>/context.tar` and, when it is missing, upload it
//! (Python: `obstore` single or multipart `PUT`; TypeScript:
//! `@aws-sdk/lib-storage` multipart, `ListObjectsV2` first). This is the
//! small S3 subset those calls use, path-style, on the gateway itself, over
//! files under the gateway directory.
//!
//! Every API key has its own credentials and its own `<org>` namespace, and
//! every request must carry a valid Signature Version 4 ([`super::sigv4`]).
//! A completed context never changes: it is stored with the SHA-256 the
//! gateway computed, and builds read only what still has that digest.

use super::sigv4::{self, Dechunk, Denied, Payload};
use super::{Daytona, error};
use crate::auth::KeyEntry;
use crate::spool::{Budget, Spool, SpoolError, Spooled, file_body, private_dir};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::routing::any;
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use http::request::Parts;
use http::{HeaderMap, Method, Request, Response, StatusCode, header};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

pub const BUCKET: &str = "daytona-volume-builds";
/// The largest object accepted (a build context), however many parts it
/// comes in.
const MAX_OBJECT: u64 = 4 << 30;
/// A multipart upload nobody touched for this long is dropped.
const UPLOAD_IDLE: Duration = Duration::from_secs(3600);
/// The most parts S3 takes.
const MAX_PARTS: u32 = 10_000;
/// Largest body of a request that is no upload.
const MAX_CONTROL_BODY: usize = 2 << 20;
/// The name of every object, after its namespace and hash.
const CONTEXT: &str = "context.tar";
/// Beside it: the SHA-256 the gateway computed.
const DIGEST: &str = "sha256";

pub struct ObjectStore {
    root: PathBuf,
    /// What every key's credentials are derived from (new per gateway run).
    secret: String,
    max_object: u64,
    upload_idle: Duration,
    uploads: Arc<Mutex<HashMap<String, Upload>>>,
}

struct Upload {
    object: Object,
    parts: BTreeMap<u32, Spooled>,
    /// What all parts together may still take.
    budget: Arc<Budget>,
    touched: Instant,
}

/// S3 credentials of one API key.
pub struct Credentials {
    pub access_key: String,
    pub secret: String,
}

/// `<namespace>/<hash>/context.tar`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Object {
    namespace: String,
    hash: String,
}

impl Object {
    fn parse(key: &str) -> Option<Object> {
        let mut parts = key.split('/');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(ns), Some(hash), Some(CONTEXT), None)
                if valid_hash(&ns.replace('-', "")) && valid_hash(hash) =>
            {
                Some(Object {
                    namespace: ns.into(),
                    hash: hash.into(),
                })
            }
            _ => None,
        }
    }

    fn key(&self) -> String {
        format!("{}/{}/{CONTEXT}", self.namespace, self.hash)
    }
}

fn valid_hash(h: &str) -> bool {
    !h.is_empty() && h.len() <= 128 && h.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The namespace (`organizationId`) of the key with this id.
fn namespace(key_id: &str) -> String {
    format!("cua-{key_id}")
}

impl ObjectStore {
    pub fn new(root: PathBuf) -> Self {
        // What a gateway that stopped left unfinished.
        for d in ["incoming", "stage", "uploads"] {
            let _ = std::fs::remove_dir_all(root.join(d));
        }
        if let Err(e) =
            std::fs::create_dir_all(&root).and_then(|()| crate::tls::restrict_dir(&root))
        {
            tracing::warn!("compat: object store {}: {e}", root.display());
        }
        Self {
            root,
            secret: crate::auth::new_token(),
            max_object: MAX_OBJECT,
            upload_idle: UPLOAD_IDLE,
            uploads: Arc::default(),
        }
    }

    /// The credentials of `key`, the same for as long as the gateway runs.
    pub fn credentials(&self, key: &KeyEntry) -> Credentials {
        let derive = |what: &str| {
            let mut mac = Hmac::<Sha256>::new_from_slice(self.secret.as_bytes()).expect("hmac key");
            mac.update(what.as_bytes());
            mac.update(key.key.as_bytes());
            hex::encode(mac.finalize().into_bytes())
        };
        Credentials {
            access_key: format!("CUA{}", derive("access\0")[..32].to_uppercase()),
            secret: derive("secret\0"),
        }
    }

    fn dir_of(&self, o: &Object) -> PathBuf {
        self.root
            .join("objects")
            .join(BUCKET)
            .join(&o.namespace)
            .join(&o.hash)
    }

    fn incoming(&self) -> PathBuf {
        self.root.join("incoming")
    }

    /// The digest of a completed object.
    fn digest_of(&self, o: &Object) -> Option<String> {
        std::fs::read_to_string(self.dir_of(o).join(DIGEST)).ok()
    }

    /// A new private directory for one build's files, removed on drop.
    pub fn stage(&self) -> io::Result<tempfile::TempDir> {
        private_dir(&self.root.join("stage"))
    }

    /// Makes an upload the object `o`, whole or not at all. An object that is
    /// there stays: `false` unless it has the same content.
    fn publish(&self, o: &Object, upload: Spooled) -> io::Result<bool> {
        let sha256 = upload.sha256.clone();
        let stage = private_dir(&self.incoming())?;
        let new = stage.path().join("object");
        std::fs::create_dir(&new)?;
        std::fs::write(new.join(DIGEST), &sha256)?;
        upload.persist(&new.join(CONTEXT))?;
        let dir = self.dir_of(o);
        std::fs::create_dir_all(dir.parent().expect("a namespace"))?;
        // A rename never replaces a directory that has files in it.
        match std::fs::rename(&new, &dir) {
            Ok(()) => Ok(true),
            Err(e) => match self.digest_of(o) {
                Some(have) => Ok(have == sha256),
                None => Err(e),
            },
        }
    }

    fn delete(&self, o: &Object) -> io::Result<()> {
        let stage = private_dir(&self.incoming())?;
        match std::fs::rename(self.dir_of(o), stage.path().join("object")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Starts a multipart upload, dropped once idle for too long.
    async fn start_upload(&self, object: Object) -> String {
        let id = crate::auth::new_token();
        self.uploads.lock().await.insert(
            id.clone(),
            Upload {
                object,
                parts: BTreeMap::new(),
                budget: Budget::new(self.max_object, 0),
                touched: Instant::now(),
            },
        );
        let (uploads, id2) = (Arc::downgrade(&self.uploads), id.clone());
        let idle = self.upload_idle;
        tokio::spawn(async move {
            let mut at = Instant::now() + idle;
            loop {
                tokio::time::sleep_until(at).await;
                let Some(uploads) = uploads.upgrade() else {
                    return;
                };
                let mut uploads = uploads.lock().await;
                let Some(u) = uploads.get(&id2) else { return };
                at = u.touched + idle;
                if at <= Instant::now() {
                    uploads.remove(&id2);
                    return;
                }
            }
        });
        id
    }

    /// The extracted contexts the key with id `key_id` uploaded as `hashes`,
    /// each in its own directory (extracted once). A hash that key never
    /// uploaded is an error.
    pub async fn context_roots(
        &self,
        key_id: &str,
        hashes: &[String],
    ) -> Result<Vec<PathBuf>, String> {
        let mut out = Vec::new();
        for h in hashes {
            if !valid_hash(h) {
                return Err(format!("invalid context hash {h:?}"));
            }
            let o = Object {
                namespace: namespace(key_id),
                hash: h.clone(),
            };
            let sha256 = self
                .digest_of(&o)
                .filter(|d| d.len() == 64 && valid_hash(d))
                .ok_or_else(|| format!("build context {h} was not uploaded"))?;
            // Named by content, and there only once whole.
            let dir = self.root.join("contexts").join(&o.namespace).join(&sha256);
            if !dir.is_dir() {
                let (tarball, dir) = (self.dir_of(&o).join(CONTEXT), dir.clone());
                tokio::task::spawn_blocking(move || extract(&tarball, &sha256, &dir))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| format!("unpacking the build context: {e}"))?;
            }
            out.push(dir);
        }
        Ok(out)
    }
}

/// Unpacks `tarball`, which must have the digest `sha256`, into a private
/// directory and moves it to `dir`.
fn extract(tarball: &FsPath, sha256: &str, dir: &FsPath) -> Result<(), String> {
    let text = |e: io::Error| e.to_string();
    let stage = private_dir(dir.parent().expect("a namespace")).map_err(text)?;
    let tree = stage.path().join("tree");
    let mut from = Hashed {
        inner: std::fs::File::open(tarball).map_err(text)?,
        sha256: Sha256::new(),
    };
    cua_image::rootfs::unpack_tree(io::BufReader::with_capacity(1 << 20, &mut from), &tree)
        .map_err(|e| e.to_string())?;
    // Bytes after the end of the archive are part of the digest.
    io::copy(&mut from, &mut io::sink()).map_err(text)?;
    if hex::encode(from.sha256.finalize()) != sha256 {
        return Err("its content is not what was uploaded".into());
    }
    match std::fs::rename(&tree, dir) {
        // Another build unpacked it first.
        Err(_) if dir.is_dir() => Ok(()),
        r => r.map_err(text),
    }
}

/// Hashes what is read through it.
struct Hashed<R> {
    inner: R,
    sha256: Sha256,
}

impl<R: Read> Read for Hashed<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.sha256.update(&buf[..n]);
        Ok(n)
    }
}

pub fn routes(d: Arc<Daytona>) -> Router {
    Router::new()
        .route(
            "/api/object-storage/push-access",
            axum::routing::get(push_access),
        )
        .route(&format!("/{BUCKET}"), any(bucket))
        // path-style clients (the AWS SDK) put a slash after the bucket
        .route(&format!("/{BUCKET}/"), any(bucket))
        .route(&format!("/{BUCKET}/{{*key}}"), any(object))
        .with_state(d)
}

/// `GET /object-storage/push-access` (`StorageAccessDto`).
async fn push_access(State(d): State<Arc<Daytona>>, h: HeaderMap) -> Response<Body> {
    let Some(key) = d.caller(&h).await else {
        return error(StatusCode::UNAUTHORIZED, "Invalid credentials");
    };
    let c = d.objects.credentials(&key);
    super::ok_json(serde_json::json!({
        "accessKey": c.access_key,
        "secret": c.secret,
        "sessionToken": "cua",
        "storageUrl": d.cfg.object_url(),
        "organizationId": namespace(&key.id()),
        "bucket": BUCKET,
        "region": "us-east-1",
    }))
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn s3_error(status: StatusCode, code: &str, msg: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/xml")
        .body(Body::from(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{}</Message></Error>",
            escape(msg)
        )))
        .expect("response")
}

fn internal(e: impl std::fmt::Display) -> Response<Body> {
    s3_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalError",
        &e.to_string(),
    )
}

fn access_denied() -> Response<Body> {
    s3_error(StatusCode::FORBIDDEN, "AccessDenied", "Access Denied")
}

fn no_such_upload() -> Response<Body> {
    s3_error(StatusCode::NOT_FOUND, "NoSuchUpload", "no such upload")
}

fn exists() -> Response<Body> {
    s3_error(
        StatusCode::PRECONDITION_FAILED,
        "PreconditionFailed",
        "This context is complete and cannot be replaced with other content",
    )
}

fn xml(body: String) -> Response<Body> {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/xml")
        .body(Body::from(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>{body}"
        )))
        .expect("response")
}

fn empty(status: StatusCode) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(Body::empty())
        .expect("response")
}

fn etag(md5: &[u8]) -> Response<Body> {
    Response::builder()
        .header(header::ETAG, format!("\"{}\"", hex::encode(md5)))
        .body(Body::empty())
        .expect("response")
}

/// The namespace a correctly signed request may use, and what its signature
/// says about the body.
async fn authorize(d: &Daytona, req: &Parts) -> Result<(String, Payload), Response<Body>> {
    let id = sigv4::access_key(&req.headers).ok_or_else(access_denied)?;
    let mut found = None;
    for k in &d.keys.read().await.keys {
        let c = d.objects.credentials(k);
        if crate::auth::same(&c.access_key, id) {
            found = Some((namespace(&k.id()), c.secret));
        }
    }
    let (ns, secret) = found.ok_or_else(access_denied)?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let payload = sigv4::verify(req, &secret, now).map_err(|Denied(code, msg)| {
        let status = match code {
            "InvalidRequest" | "AuthorizationHeaderMalformed" => StatusCode::BAD_REQUEST,
            _ => StatusCode::FORBIDDEN,
        };
        s3_error(status, code, msg)
    })?;
    Ok((ns, payload))
}

async fn bucket(
    State(d): State<Arc<Daytona>>,
    Query(q): Query<HashMap<String, String>>,
    req: Request<Body>,
) -> Response<Body> {
    let (req, _) = req.into_parts();
    let ns = match authorize(&d, &req).await {
        Ok((ns, _)) => ns,
        Err(r) => return r,
    };
    if req.method != Method::GET {
        return s3_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "MethodNotAllowed",
            "method not allowed",
        );
    }
    let prefix = q.get("prefix").cloned().unwrap_or_default();
    if !prefix.starts_with(&format!("{ns}/")) {
        return access_denied();
    }
    let max: usize = q
        .get("max-keys")
        .and_then(|m| m.parse().ok())
        .unwrap_or(1000);
    let mut objects: Vec<Object> =
        std::fs::read_dir(d.objects.root.join("objects").join(BUCKET).join(&ns))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                Some(Object {
                    namespace: ns.clone(),
                    hash: e.file_name().into_string().ok()?,
                })
            })
            .filter(|o| o.key().starts_with(&prefix))
            .collect();
    objects.sort_by(|a, b| a.hash.cmp(&b.hash));
    let shown = &objects[..objects.len().min(max)];
    let contents: String = shown
        .iter()
        .map(|o| {
            let len = std::fs::metadata(d.objects.dir_of(o).join(CONTEXT)).map_or(0, |m| m.len());
            format!(
                "<Contents><Key>{}</Key><Size>{len}</Size><StorageClass>STANDARD</StorageClass></Contents>",
                escape(&o.key())
            )
        })
        .collect();
    xml(format!(
        "<ListBucketResult><Name>{BUCKET}</Name><Prefix>{}</Prefix><KeyCount>{}</KeyCount><MaxKeys>{max}</MaxKeys><IsTruncated>{}</IsTruncated>{contents}</ListBucketResult>",
        escape(&prefix),
        shown.len(),
        objects.len() > max
    ))
}

fn spool_error(e: SpoolError) -> Response<Body> {
    match e {
        SpoolError::Io(e) => internal(e),
        e => s3_error(StatusCode::BAD_REQUEST, "EntityTooLarge", &e.to_string()),
    }
}

/// Writes an uploaded body to disk and checks it against its signature.
async fn receive(
    store: &ObjectStore,
    body: Body,
    payload: Payload,
    budget: Arc<Budget>,
) -> Result<Spooled, Response<Body>> {
    let bad = |m: &str| s3_error(StatusCode::BAD_REQUEST, "InvalidRequest", m);
    let mut spool = Spool::create(&store.incoming(), store.max_object, budget).map_err(internal)?;
    let (mut chunks, sha256) = match payload {
        Payload::Unsigned => (None, None),
        Payload::Sha256(h) => (None, Some(h)),
        Payload::Chunked(signer) => (Some(Dechunk::new(signer)), None),
    };
    let mut body = body.into_data_stream();
    while let Some(data) = body.next().await {
        let data = data.map_err(|e| bad(&e.to_string()))?;
        match &mut chunks {
            Some(c) => {
                let data = c.feed(&data).map_err(bad)?;
                spool.write(&data).await
            }
            None => spool.write(&data).await,
        }
        .map_err(spool_error)?;
    }
    if chunks.is_some_and(|c| !c.is_done()) {
        return Err(bad("truncated aws-chunked body"));
    }
    let up = spool.finish().await.map_err(internal)?;
    if sha256.is_some_and(|want| want != up.sha256) {
        return Err(s3_error(
            StatusCode::BAD_REQUEST,
            "XAmzContentSHA256Mismatch",
            "The provided x-amz-content-sha256 does not match what was computed",
        ));
    }
    Ok(up)
}

/// Checks the small body of a request that is no upload.
async fn check_body(body: Body, payload: &Payload) -> Result<(), Response<Body>> {
    let refused = |m: &str| s3_error(StatusCode::BAD_REQUEST, "InvalidRequest", m);
    let bytes = axum::body::to_bytes(body, MAX_CONTROL_BODY)
        .await
        .map_err(|e| refused(&e.to_string()))?;
    match payload {
        Payload::Sha256(want) if hex::encode(Sha256::digest(&bytes)) != *want => {
            Err(refused("the body does not match x-amz-content-sha256"))
        }
        _ => Ok(()),
    }
}

async fn object(
    State(d): State<Arc<Daytona>>,
    Path(key): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    req: Request<Body>,
) -> Response<Body> {
    let (req, body) = req.into_parts();
    let (ns, payload) = match authorize(&d, &req).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if !key.starts_with(&format!("{ns}/")) {
        return access_denied();
    }
    let Some(o) = Object::parse(&key) else {
        return s3_error(StatusCode::BAD_REQUEST, "InvalidArgument", "invalid key");
    };
    let part = q.get("partNumber").map(String::as_str);
    let r = match (req.method, q.get("uploadId"), part) {
        (Method::POST, None, _) if q.contains_key("uploads") => {
            initiate(&d.objects, o, body, payload).await
        }
        (Method::PUT, Some(id), Some(n)) => put_part(&d.objects, &o, id, n, body, payload).await,
        (Method::POST, Some(id), _) => complete(&d, &o, id, body, payload).await,
        (Method::DELETE, Some(id), _) => {
            let mut uploads = d.objects.uploads.lock().await;
            if uploads.get(id).is_some_and(|u| u.object == o) {
                uploads.remove(id);
            }
            Ok(empty(StatusCode::NO_CONTENT))
        }
        (Method::PUT, None, None) => put(&d.objects, &o, body, payload).await,
        (Method::HEAD, None, _) => Ok(get(&d.objects, &o, false).await),
        (Method::GET, None, _) => Ok(get(&d.objects, &o, true).await),
        (Method::DELETE, None, _) => d
            .objects
            .delete(&o)
            .map(|()| empty(StatusCode::NO_CONTENT))
            .map_err(internal),
        _ => Err(s3_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "MethodNotAllowed",
            "method not allowed",
        )),
    };
    r.unwrap_or_else(|e| e)
}

type Answer = Result<Response<Body>, Response<Body>>;

async fn initiate(store: &ObjectStore, o: Object, body: Body, payload: Payload) -> Answer {
    check_body(body, &payload).await?;
    let key = o.key();
    let id = store.start_upload(o).await;
    Ok(xml(format!(
        "<InitiateMultipartUploadResult><Bucket>{BUCKET}</Bucket><Key>{key}</Key><UploadId>{id}</UploadId></InitiateMultipartUploadResult>"
    )))
}

async fn put_part(
    store: &ObjectStore,
    o: &Object,
    id: &str,
    n: &str,
    body: Body,
    payload: Payload,
) -> Answer {
    let n = n
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=MAX_PARTS).contains(n))
        .ok_or_else(|| s3_error(StatusCode::BAD_REQUEST, "InvalidArgument", "bad partNumber"))?;
    let budget = {
        let mut uploads = store.uploads.lock().await;
        let u = uploads
            .get_mut(id)
            .filter(|u| u.object == *o)
            .ok_or_else(no_such_upload)?;
        u.touched = Instant::now();
        u.budget.clone()
    };
    let part = receive(store, body, payload, budget).await?;
    let mut uploads = store.uploads.lock().await;
    let u = uploads.get_mut(id).ok_or_else(no_such_upload)?;
    u.touched = Instant::now();
    let md5 = part.md5;
    u.parts.insert(n, part);
    Ok(etag(&md5))
}

async fn complete(d: &Daytona, o: &Object, id: &str, body: Body, payload: Payload) -> Answer {
    let store = &d.objects;
    check_body(body, &payload).await?;
    let up = {
        let mut uploads = store.uploads.lock().await;
        if !uploads.get(id).is_some_and(|u| u.object == *o) {
            return Err(no_such_upload());
        }
        uploads.remove(id).expect("looked up")
    };
    if up.parts.is_empty() {
        return Err(s3_error(
            StatusCode::BAD_REQUEST,
            "MalformedXML",
            "an upload needs at least one part",
        ));
    }
    let max = store.max_object;
    let mut whole = Spool::create(&store.incoming(), max, Budget::new(max, 0)).map_err(internal)?;
    for p in up.parts.values() {
        whole.write_file(p.path()).await.map_err(spool_error)?;
    }
    let whole = whole.finish().await.map_err(internal)?;
    let md5 = hex::encode(whole.md5);
    if !store.publish(o, whole).map_err(internal)? {
        return Err(exists());
    }
    let key = o.key();
    Ok(xml(format!(
        "<CompleteMultipartUploadResult><Location>{}/{BUCKET}/{key}</Location><Bucket>{BUCKET}</Bucket><Key>{key}</Key><ETag>\"{md5}-{}\"</ETag></CompleteMultipartUploadResult>",
        d.cfg.object_url(),
        up.parts.len()
    )))
}

async fn put(store: &ObjectStore, o: &Object, body: Body, payload: Payload) -> Answer {
    let budget = Budget::new(store.max_object, 0);
    let up = receive(store, body, payload, budget).await?;
    let md5 = up.md5;
    match store.publish(o, up).map_err(internal)? {
        true => Ok(etag(&md5)),
        false => Err(exists()),
    }
}

async fn get(store: &ObjectStore, o: &Object, with_body: bool) -> Response<Body> {
    let file = tokio::fs::File::open(store.dir_of(o).join(CONTEXT)).await;
    let (file, len) = match file {
        Ok(f) => match f.metadata().await {
            Ok(m) => (f, m.len()),
            Err(e) => return internal(e),
        },
        Err(_) if with_body => {
            return s3_error(
                StatusCode::NOT_FOUND,
                "NoSuchKey",
                "The specified key does not exist.",
            );
        }
        Err(_) => return empty(StatusCode::NOT_FOUND),
    };
    Response::builder()
        .header(header::CONTENT_LENGTH, len)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(if with_body {
            file_body(file)
        } else {
            Body::empty()
        })
        .expect("response")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(ns: &str, hash: &str) -> Object {
        Object {
            namespace: namespace(ns),
            hash: hash.into(),
        }
    }

    async fn upload(s: &ObjectStore, o: &Object, data: &[u8]) -> bool {
        let max = s.max_object;
        let mut w = Spool::create(&s.incoming(), max, Budget::new(max, 0)).unwrap();
        w.write(data).await.unwrap();
        s.publish(o, w.finish().await.unwrap()).unwrap()
    }

    #[test]
    fn only_a_context_of_a_namespace_is_a_key() {
        let o = Object::parse("cua-1/abc/context.tar").unwrap();
        assert_eq!(o.key(), "cua-1/abc/context.tar");
        for bad in [
            "",
            "../a/context.tar",
            "a/../context.tar",
            "a//context.tar",
            "/a/context.tar",
            "a/b/other",
            "a/b/context.tar/c",
            "a/b.c/context.tar",
        ] {
            assert!(Object::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_completed_context_is_immutable() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path().join("s"));
        let o = object("a", "h");
        assert!(upload(&s, &o, b"one").await);
        assert!(upload(&s, &o, b"one").await, "the same content again");
        assert!(!upload(&s, &o, b"two").await);
        assert_eq!(std::fs::read(s.dir_of(&o).join(CONTEXT)).unwrap(), b"one");
        assert_eq!(std::fs::read_dir(s.incoming()).unwrap().count(), 0);
        // Changed on disk behind the store: a build refuses it.
        std::fs::write(s.dir_of(&o).join(CONTEXT), [0u8; 1024]).unwrap();
        let e = s.context_roots("a", &["h".into()]).await.unwrap_err();
        assert!(e.contains("not what was uploaded"), "{e}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_context_whose_marker_is_a_symlink_never_touches_its_target() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path().join("s"));
        let host = d.path().join("host");
        std::fs::write(&host, b"host file").unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, ".done", &host).unwrap();
        let tarball = b.into_inner().unwrap();
        assert!(upload(&s, &object("a", "h"), &tarball).await);
        for _ in 0..2 {
            let e = s.context_roots("a", &["h".into()]).await.unwrap_err();
            assert!(e.contains("symlink"), "{e}");
            assert_eq!(std::fs::read(&host).unwrap(), b"host file");
        }
    }

    #[tokio::test]
    async fn contexts_are_read_only_by_the_key_that_uploaded_them() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::new(d.path().join("s"));
        let empty_tar = vec![0u8; 1024];
        assert!(upload(&s, &object("a", "h"), &empty_tar).await);
        let hashes = ["h".to_string()];
        assert_eq!(s.context_roots("a", &hashes).await.unwrap().len(), 1);
        let e = s.context_roots("b", &hashes).await.unwrap_err();
        assert!(e.contains("was not uploaded"), "{e}");
    }

    #[tokio::test]
    async fn the_parts_of_an_upload_share_one_limit() {
        let d = tempfile::tempdir().unwrap();
        let mut s = ObjectStore::new(d.path().join("s"));
        s.max_object = 10;
        let o = object("a", "h");
        let id = s.start_upload(o.clone()).await;
        let part = |n: &'static str, data: &'static str| {
            put_part(&s, &o, &id, n, Body::from(data), Payload::Unsigned)
        };
        part("1", "123456").await.unwrap();
        let r = part("2", "12345").await.unwrap_err();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let text = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        assert!(String::from_utf8_lossy(&text).contains("EntityTooLarge"));
        // The refused part left nothing, and one that fits still goes in.
        assert_eq!(std::fs::read_dir(s.incoming()).unwrap().count(), 1);
        part("2", "1234").await.unwrap();
        assert!(part("0", "").await.is_err());
        assert!(part("10001", "").await.is_err());
    }

    #[tokio::test]
    async fn an_abandoned_upload_is_dropped_with_its_parts() {
        let d = tempfile::tempdir().unwrap();
        let mut s = ObjectStore::new(d.path().join("s"));
        s.upload_idle = Duration::from_millis(300);
        let o = object("a", "h");
        let id = s.start_upload(o.clone()).await;
        put_part(&s, &o, &id, "1", Body::from("x"), Payload::Unsigned)
            .await
            .unwrap();
        assert_eq!(std::fs::read_dir(s.incoming()).unwrap().count(), 1);
        for _ in 0..100 {
            if s.uploads.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(s.uploads.lock().await.is_empty());
        assert_eq!(std::fs::read_dir(s.incoming()).unwrap().count(), 0);
    }
}
