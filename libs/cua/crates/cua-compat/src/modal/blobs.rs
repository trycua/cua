//! Blob storage for the gateway, under `<dir>/blobs`: content-addressed files
//! (mount files, image context files) and upload-by-URL blobs (`BlobCreate`
//! then an HTTP `PUT`, `BlobGet` then an HTTP `GET`).
//!
//! An upload-by-URL blob belongs to the API key that asked for its URL. A URL
//! carries a token the gateway signed for one blob, one method, one size and
//! a limited time. Blobs only carry data from one call to the next, so they
//! expire, and the ones of a key share a quota.

use crate::modal::{Modal, jwt};
use crate::spool::{Budget, Spool, SpoolError, Spooled, file_body};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{Method, Request, Response, StatusCode, header};
use futures_util::StreamExt;
use sha2::Digest as _;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// The largest blob (what S3 takes in one `PUT`).
const MAX_BLOB: u64 = 5 << 30;
/// What the blobs of one API key may use on disk.
const MAX_KEY: u64 = 64 << 30;
/// How long an upload or download URL is good for.
const URL_TTL_S: u64 = 3600;
/// How long a blob is kept (Modal keeps results for a week).
const BLOB_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const SWEEP_EVERY: Duration = Duration::from_secs(3600);

pub struct Blobs {
    dir: PathBuf,
    max_blob: u64,
    max_key: u64,
    ttl: Duration,
    /// Bytes on disk by API key id.
    used: Mutex<HashMap<String, Arc<Budget>>>,
    /// Held while a blob is replaced or removed, so its size is counted once.
    moving: Mutex<()>,
    swept: Mutex<Option<Instant>>,
}

fn valid_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() < 80 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Blobs {
    pub fn open(dir: PathBuf) -> std::io::Result<Blobs> {
        // What a gateway that stopped left unfinished, and the blobs of a
        // version that kept no owner (the calls they served are over).
        for d in ["incoming", "id"] {
            let _ = std::fs::remove_dir_all(dir.join(d));
        }
        for d in ["incoming", "sha256", "keys"] {
            std::fs::create_dir_all(dir.join(d))?;
        }
        Ok(Blobs {
            dir,
            max_blob: MAX_BLOB,
            max_key: MAX_KEY,
            ttl: BLOB_TTL,
            used: Mutex::default(),
            moving: Mutex::default(),
            swept: Mutex::default(),
        })
    }

    fn sha_path(&self, hex: &str) -> PathBuf {
        self.dir.join("sha256").join(hex.to_ascii_lowercase())
    }

    fn incoming(&self) -> PathBuf {
        self.dir.join("incoming")
    }

    fn key_dir(&self, key: &str) -> PathBuf {
        self.dir.join("keys").join(key)
    }

    fn id_path(&self, key: &str, id: &str) -> Option<PathBuf> {
        (valid_id(key) && valid_id(id)).then(|| self.key_dir(key).join(id))
    }

    pub fn has_sha(&self, hex: &str) -> bool {
        valid_hex(hex) && self.sha_path(hex).is_file()
    }

    /// Stores `data` by its SHA-256 (verified against `claimed` when given).
    pub fn put_sha(&self, claimed: Option<&str>, data: &[u8]) -> Result<String, String> {
        let hex = hex::encode(sha2::Sha256::digest(data));
        if let Some(c) = claimed
            && !c.eq_ignore_ascii_case(&hex)
        {
            return Err(format!("sha256 mismatch: expected {c}, got {hex}"));
        }
        let p = self.sha_path(&hex);
        if !p.is_file() {
            crate::tls::write_file(&p, data, 0o600).map_err(|e| e.to_string())?;
        }
        Ok(hex)
    }

    pub fn get_sha(&self, hex: &str) -> Option<Vec<u8>> {
        if !valid_hex(hex) {
            return None;
        }
        std::fs::read(self.sha_path(hex)).ok()
    }

    /// Stores blob `id` of `key` by its SHA-256, which must be `claimed`, and
    /// removes the blob.
    pub fn move_to_sha(&self, key: &str, id: &str, claimed: &str) -> Result<(), String> {
        let text = |e: std::io::Error| e.to_string();
        let from = self.id_path(key, id).ok_or("invalid blob id")?;
        let mut from = std::fs::File::open(from).map_err(text)?;
        let mut to = tempfile::NamedTempFile::new_in(self.incoming()).map_err(text)?;
        let mut sha256 = sha2::Sha256::new();
        let mut buf = vec![0u8; 256 << 10];
        loop {
            let n = from.read(&mut buf).map_err(text)?;
            if n == 0 {
                break;
            }
            sha256.update(&buf[..n]);
            to.write_all(&buf[..n]).map_err(text)?;
        }
        let hex = hex::encode(sha256.finalize());
        if !claimed.eq_ignore_ascii_case(&hex) {
            return Err(format!("sha256 mismatch: expected {claimed}, got {hex}"));
        }
        to.persist(self.sha_path(&hex)).map_err(|e| text(e.error))?;
        self.remove(key, id);
        Ok(())
    }

    /// The disk use of `key` (read from disk the first time).
    fn budget(&self, key: &str) -> Arc<Budget> {
        let mut used = self.used.lock().expect("blob use");
        used.entry(key.to_string())
            .or_insert_with(|| {
                let on_disk = std::fs::read_dir(self.key_dir(key))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|e| e.metadata().ok())
                    .map(|m| m.len())
                    .sum();
                Budget::new(self.max_key, on_disk)
            })
            .clone()
    }

    /// Whether `key` may upload a blob of `len` bytes now, once its expired
    /// blobs are gone.
    pub fn admit(&self, key: &str, len: u64) -> Result<(), String> {
        if len > self.max_blob {
            return Err(format!(
                "a blob of {len} bytes is larger than the limit of {} bytes",
                self.max_blob
            ));
        }
        let budget = self.budget(key);
        if budget.room() < len {
            self.expire(key);
        }
        if budget.room() < len {
            return Err(format!(
                "the blobs of this API key would use more than the limit of {} bytes",
                self.max_key
            ));
        }
        Ok(())
    }

    /// Makes a finished upload blob `id` of `key`.
    fn store(&self, key: &str, id: &str, upload: Spooled) -> std::io::Result<()> {
        let path = self
            .id_path(key, id)
            .ok_or_else(|| std::io::Error::other("invalid blob id"))?;
        std::fs::create_dir_all(self.key_dir(key))?;
        let budget = self.budget(key);
        let _moving = self.moving.lock().expect("blob files");
        let old = std::fs::metadata(&path).map_or(0, |m| m.len());
        upload.persist(&path)?;
        budget.release(old);
        Ok(())
    }

    fn remove(&self, key: &str, id: &str) {
        let Some(path) = self.id_path(key, id) else {
            return;
        };
        let budget = self.budget(key);
        let _moving = self.moving.lock().expect("blob files");
        let len = std::fs::metadata(&path).map_or(0, |m| m.len());
        if std::fs::remove_file(&path).is_ok() {
            budget.release(len);
        }
    }

    /// Removes the expired blobs of `key`.
    fn expire(&self, key: &str) {
        let now = SystemTime::now();
        for e in std::fs::read_dir(self.key_dir(key))
            .into_iter()
            .flatten()
            .flatten()
        {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age >= self.ttl));
            if old && let Some(id) = e.file_name().to_str() {
                self.remove(key, id);
            }
        }
    }

    /// Removes expired blobs, now and then.
    pub fn sweep(&self) {
        {
            let mut swept = self.swept.lock().expect("blob sweep");
            if swept.is_some_and(|at| at.elapsed() < SWEEP_EVERY) {
                return;
            }
            *swept = Some(Instant::now());
        }
        for e in std::fs::read_dir(self.dir.join("keys"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Some(key) = e.file_name().to_str() {
                self.expire(key);
            }
        }
    }

    pub fn has_id(&self, key: &str, id: &str) -> bool {
        self.id_path(key, id).is_some_and(|p| p.is_file())
    }
}

/// The path and query of a URL that lets its holder `method` blob `id` of
/// `key`, with a body of at most `max` bytes, for a limited time.
pub fn signed_path(signer: &jwt::Signer, key: &str, id: &str, method: &Method, max: u64) -> String {
    let token = signer.mint_with(
        "blob",
        id,
        URL_TTL_S,
        serde_json::json!({"key": key, "method": method.as_str(), "max": max}),
    );
    format!("/_cua/blob/{id}?token={token}")
}

/// The key id and size limit a URL token grants for `method` on `id`.
fn granted(
    signer: &jwt::Signer,
    token: &str,
    id: &str,
    method: &Method,
) -> Result<(String, u64), &'static str> {
    let claims = signer.verify(token, "blob")?;
    if claims["sub"] != id {
        return Err("the URL is for another blob");
    }
    if claims["method"] != method.as_str() {
        return Err("the URL is for another method");
    }
    match (claims["key"].as_str(), claims["max"].as_u64()) {
        (Some(key), Some(max)) => Ok((key.to_string(), max)),
        _ => Err("malformed token"),
    }
}

fn plain(status: StatusCode, msg: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(Body::from(msg.to_string()))
        .expect("response")
}

/// `PUT /_cua/blob/<id>?token=` stores an upload (answering S3-style: 200 and
/// the body's quoted MD5 as `ETag`, rejecting a `Content-MD5` mismatch);
/// `GET` serves it. The token is the one of [`signed_path`].
pub async fn serve(
    State(m): State<Arc<Modal>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    req: Request<Body>,
) -> Response<Body> {
    let token = q.get("token").map(String::as_str).unwrap_or_default();
    let (key, max) = match granted(&m.signer, token, &id, req.method()) {
        Ok(g) => g,
        Err(why) => return plain(StatusCode::FORBIDDEN, why),
    };
    match *req.method() {
        Method::PUT => put(&m.blobs, &key, &id, max, req).await,
        Method::GET => get(&m.blobs, &key, &id).await,
        _ => plain(StatusCode::METHOD_NOT_ALLOWED, "PUT or GET"),
    }
}

async fn put(blobs: &Blobs, key: &str, id: &str, max: u64, req: Request<Body>) -> Response<Body> {
    use base64::Engine;
    let (req, body) = req.into_parts();
    let text = |n: &str| req.headers.get(n).and_then(|v| v.to_str().ok());
    let failed = |e: SpoolError| {
        let status = match e {
            SpoolError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            SpoolError::OverBudget => StatusCode::INSUFFICIENT_STORAGE,
            SpoolError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        plain(status, &e.to_string())
    };
    let declared = text("content-length").and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max) {
        return failed(SpoolError::TooLarge);
    }
    if let Err(e) = blobs.admit(key, declared.unwrap_or(0)) {
        return plain(StatusCode::INSUFFICIENT_STORAGE, &e);
    }
    let mut spool = match Spool::create(&blobs.incoming(), max, blobs.budget(key)) {
        Ok(s) => s,
        Err(e) => return failed(e.into()),
    };
    let mut body = body.into_data_stream();
    while let Some(data) = body.next().await {
        match data {
            Ok(data) => {
                if let Err(e) = spool.write(&data).await {
                    return failed(e);
                }
            }
            Err(e) => return plain(StatusCode::BAD_REQUEST, &e.to_string()),
        }
    }
    let upload = match spool.finish().await {
        Ok(u) => u,
        Err(e) => return failed(e.into()),
    };
    let md5 = upload.md5;
    if text("content-md5")
        .is_some_and(|want| want != base64::engine::general_purpose::STANDARD.encode(md5))
    {
        return plain(
            StatusCode::BAD_REQUEST,
            "The Content-MD5 you specified did not match what we received.",
        );
    }
    if let Err(e) = blobs.store(key, id, upload) {
        return failed(e.into());
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::ETAG, format!("\"{}\"", hex::encode(md5)))
        .body(Body::empty())
        .expect("response")
}

async fn get(blobs: &Blobs, key: &str, id: &str) -> Response<Body> {
    let Some(path) = blobs.id_path(key, id) else {
        return plain(StatusCode::NOT_FOUND, "no such blob");
    };
    let Ok(file) = tokio::fs::File::open(path).await else {
        return plain(StatusCode::NOT_FOUND, "no such blob");
    };
    match file.metadata().await {
        Ok(m) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, m.len())
            .body(file_body(file))
            .expect("response"),
        Err(e) => plain(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// `GET /_cua/vol/<token>`: one block of a volume file (the URLs of
/// `VolumeGetFile2`), with the SHA-256 of the body as `Repr-Digest`.
pub async fn serve_volume(
    State(m): State<Arc<Modal>>,
    Path(token): Path<String>,
) -> Response<Body> {
    let claims = match m.signer.verify(&token, "vol") {
        Ok(c) => c,
        Err(why) => return plain(StatusCode::FORBIDDEN, why),
    };
    let (Some(vid), Some(path), Some(lo), Some(hi), Some(key), Some(read)) = (
        claims["sub"].as_str(),
        claims["path"].as_str(),
        claims["lo"].as_u64(),
        claims["hi"].as_u64(),
        claims["key"].as_str(),
        claims["read"].as_str(),
    ) else {
        return plain(StatusCode::BAD_REQUEST, "bad token");
    };
    let Some(vol) = m.db.read(|d| d.volumes.get(vid).cloned()) else {
        return plain(StatusCode::NOT_FOUND, "no such volume");
    };
    let who = m.identity_of_key(key).await;
    let cache_key = format!("{read}/{vid}/{path}");
    let data = {
        let mut cache = m.live.vol_cache.lock().await;
        match cache.as_ref() {
            Some((k, d, at))
                if *k == cache_key && at.elapsed() < std::time::Duration::from_secs(60) =>
            {
                d.clone()
            }
            _ => match m
                .backend
                .volume_read(&who, &crate::modal::Modal::vol_key(&vol, path))
                .await
            {
                Ok(d) => {
                    let d = Arc::new(d);
                    *cache = Some((cache_key, d.clone(), tokio::time::Instant::now()));
                    d
                }
                Err(e) => return plain(StatusCode::NOT_FOUND, &e.to_string()),
            },
        }
    };
    let (lo, hi) = (lo as usize, (hi as usize).min(data.len()));
    let body = if lo < hi { &data[lo..hi] } else { &[][..] };
    use base64::Engine;
    let digest = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(body));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("Repr-Digest", format!("sha-256=:{digest}:"))
        .body(Body::from(body.to_vec()))
        .expect("response")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_addressed_files_round_trip_and_verify() {
        let d = tempfile::tempdir().unwrap();
        let b = Blobs::open(d.path().to_path_buf()).unwrap();
        let sha = b.put_sha(None, b"hello").unwrap();
        assert_eq!(sha, hex::encode(sha2::Sha256::digest(b"hello")));
        assert!(b.has_sha(&sha));
        assert_eq!(b.get_sha(&sha).unwrap(), b"hello");
        assert!(b.put_sha(Some("00"), b"x").is_err());
        assert!(b.get_sha("../../etc/passwd").is_none());
        assert!(!b.has_sha("zz"));
    }

    fn gateway(limits: impl FnOnce(&mut Blobs)) -> (Arc<Modal>, tempfile::TempDir) {
        let backend = Arc::new(crate::backend::mock::MockBackend::new());
        let (mut m, dir) = Modal::for_tests(backend).unwrap();
        limits(&mut Arc::get_mut(&mut m).unwrap().blobs);
        (m, dir)
    }

    async fn send(m: &Arc<Modal>, method: Method, uri: &str, body: Body) -> (StatusCode, Vec<u8>) {
        use tower::ServiceExt;
        let req = Request::builder().method(method).uri(uri);
        let r = m.router().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = r.status();
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, body.to_vec())
    }

    fn incoming(m: &Modal) -> usize {
        std::fs::read_dir(m.blobs.incoming()).unwrap().count()
    }

    #[tokio::test]
    async fn blob_urls_are_for_one_blob_method_key_and_time() {
        let (m, _dir) = gateway(|_| {});
        let url =
            |key: &str, id: &str, method: Method| signed_path(&m.signer, key, id, &method, 100);
        let put = url("k", "bl-1", Method::PUT);
        assert_eq!(send(&m, Method::PUT, &put, "abc".into()).await.0, 200);
        let get = url("k", "bl-1", Method::GET);
        assert_eq!(
            send(&m, Method::GET, &get, Body::empty()).await,
            (StatusCode::OK, b"abc".to_vec())
        );
        // Another key's URL for the same id finds nothing.
        let other = url("other", "bl-1", Method::GET);
        assert_eq!(send(&m, Method::GET, &other, Body::empty()).await.0, 404);

        let token = |uri: &str| uri.split_once("token=").unwrap().1.to_string();
        let claims = |ttl| {
            m.signer.mint_with(
                "blob",
                "bl-1",
                ttl,
                serde_json::json!({"key": "k", "method": "PUT", "max": 100}),
            )
        };
        assert_eq!(
            send(
                &m,
                Method::PUT,
                &format!("/_cua/blob/bl-1?token={}", claims(60)),
                "abc".into()
            )
            .await
            .0,
            200
        );
        let forged = signed_path(&jwt::Signer::new("x"), "k", "bl-1", &Method::PUT, 100);
        for (what, method, uri) in [
            ("unsigned", Method::PUT, "/_cua/blob/bl-1".to_string()),
            ("unsigned read", Method::GET, "/_cua/blob/bl-1".to_string()),
            ("forged", Method::PUT, forged),
            (
                "expired",
                Method::PUT,
                format!("/_cua/blob/bl-1?token={}", claims(0)),
            ),
            ("read with a write URL", Method::GET, put.clone()),
            ("write with a read URL", Method::PUT, get.clone()),
            ("another method", Method::DELETE, put.clone()),
            (
                "another blob",
                Method::PUT,
                format!("/_cua/blob/bl-2?token={}", token(&put)),
            ),
            (
                "another scope",
                Method::PUT,
                format!("/_cua/blob/bl-1?token={}", m.signer.mint("api", "bl-1", 60)),
            ),
        ] {
            let r = send(&m, method, &uri, "other".into()).await;
            assert_eq!(r.0, StatusCode::FORBIDDEN, "{what}");
        }
        assert_eq!(send(&m, Method::GET, &get, Body::empty()).await.1, b"abc");
    }

    #[tokio::test]
    async fn an_oversized_upload_stops_at_its_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (m, _dir) = gateway(|_| {});
        let put = signed_path(&m.signer, "k", "bl-1", &Method::PUT, 1 << 20);
        // An endless body with no declared length.
        let sent = Arc::new(AtomicUsize::new(0));
        let count = sent.clone();
        let body = Body::from_stream(futures_util::stream::repeat_with(move || {
            count.fetch_add(1, Ordering::Relaxed);
            Ok::<_, std::io::Error>(bytes::Bytes::from(vec![0u8; 64 << 10]))
        }));
        let r = send(&m, Method::PUT, &put, body).await;
        assert_eq!(r.0, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(sent.load(Ordering::Relaxed) <= 18, "read past the limit");
        assert_eq!(incoming(&m), 0);
        assert!(!m.blobs.has_id("k", "bl-1"));
        assert_eq!(m.blobs.budget("k").room(), MAX_KEY);
    }

    #[tokio::test]
    async fn the_blobs_of_a_key_share_a_quota_and_expire() {
        let (m, _dir) = gateway(|b| b.max_key = 10);
        let put = |key: &'static str, id: &'static str, body: &'static str| {
            let uri = signed_path(&m.signer, key, id, &Method::PUT, 100);
            let m = m.clone();
            async move {
                // No declared length: only the bytes themselves count.
                let body = futures_util::stream::iter([Ok::<_, std::io::Error>(body)]);
                send(&m, Method::PUT, &uri, Body::from_stream(body)).await.0
            }
        };
        assert_eq!(put("a", "bl-1", "123456").await, 200);
        assert_eq!(put("a", "bl-2", "12345").await, 507);
        assert_eq!(incoming(&m), 0);
        assert_eq!(put("b", "bl-2", "12345").await, 200, "another key's quota");
        // Replacing a blob frees what it used.
        assert_eq!(put("a", "bl-1", "12").await, 200);
        assert_eq!(put("a", "bl-2", "12345").await, 200);
        assert!(m.blobs.admit("a", 4).is_err());
        // The use is read back from disk by a new gateway.
        let mut again = Blobs::open(m.blobs.dir.clone()).unwrap();
        again.max_key = 10;
        assert_eq!(again.budget("a").room(), 3);
        // Expired blobs make room.
        again.ttl = Duration::ZERO;
        again.admit("a", 10).unwrap();
        assert!(!again.has_id("a", "bl-1") && again.has_id("b", "bl-2"));
    }

    #[tokio::test]
    async fn a_blob_moves_to_its_content_address() {
        let (m, _dir) = gateway(|_| {});
        let uri = signed_path(&m.signer, "k", "bl-1", &Method::PUT, 5);
        assert_eq!(send(&m, Method::PUT, &uri, "hello".into()).await.0, 200);
        let sha = hex::encode(sha2::Sha256::digest(b"hello"));
        assert!(m.blobs.move_to_sha("k", "bl-1", &"0".repeat(64)).is_err());
        assert!(m.blobs.move_to_sha("other", "bl-1", &sha).is_err());
        m.blobs.move_to_sha("k", "bl-1", &sha).unwrap();
        assert_eq!(m.blobs.get_sha(&sha).unwrap(), b"hello");
        assert!(!m.blobs.has_id("k", "bl-1"));
        assert_eq!(m.blobs.budget("k").room(), MAX_KEY);
    }

    #[test]
    fn blob_ids_cannot_escape() {
        let d = tempfile::tempdir().unwrap();
        let b = Blobs::open(d.path().to_path_buf()).unwrap();
        assert!(b.id_path("k", "bl-abc").is_some());
        for (key, id) in [
            ("k", "../x"),
            ("..", "x"),
            ("k", ""),
            ("", "x"),
            ("k", "a/b"),
        ] {
            assert!(b.id_path(key, id).is_none(), "{key:?} {id:?}");
        }
    }
}
