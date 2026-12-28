// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `GET/HEAD/PUT/POST /files?path&method&exp&sig` — signed-URL file access
//! for browsers and `<img>` tags.
//!
//! The signature is HMAC-SHA256 (key derived from the root token) over the
//! method, absolute path, expiry and the optional response overrides, the
//! user to act as and the create-parents flag, so none of them can be
//! altered. Each field is signed with its length, so text cannot move from one
//! to another, and control characters are refused. Expiry is mandatory. A full disk answers `507 Insufficient
//! Storage`.
//!
//! A URL signed for `PUT` takes the raw body with `PUT`, or the first file
//! part of a `POST multipart/form-data` body (the upload form of other
//! sandbox APIs); both write the file atomically and the `POST` answers
//! with the JSON list `[{"name","path","type"}]`. A URL signed with a
//! `run_as` user reads and writes as that user through the file helper (see
//! [`crate::filesystem::runas`]).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, BodyDataStream};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use cua_proto::env::v1::read_file_response::Message as ReadMessage;
use cua_proto::env::v1::write_file_request::Message as WriteMessage;
use cua_proto::env::v1::{
    ErrorReason, FileType, ReadFileRequest, ReadFileResponse, StatRequest, WriteFileHeader,
    WriteFileRequest, WriteFileResponse, WriteMode,
};
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::context::ServerContext;
use crate::filesystem::runas::Acting;
use crate::filesystem::write::{AtomicWriter, WriteTarget};
use crate::filesystem::FsState;
use crate::http::multipart;

/// Longest signed-URL lifetime.
pub const MAX_SIGNED_URL_TTL: Duration = Duration::from_secs(24 * 60 * 60);

const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// A minted URL.
pub struct SignedUrl {
    /// Path and query relative to the driver base URL.
    pub url_path: String,
    /// Expiry.
    pub expires_at: SystemTime,
}

/// What a signature covers besides method, path and expiry.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Extras {
    /// Response `Content-Type` override (GET).
    pub content_type: String,
    /// Download file name (GET).
    pub download_name: String,
    /// Guest user to act as.
    pub run_as: String,
    /// Create missing parent directories (PUT).
    pub create_parents: bool,
}

/// Key purpose of the signature. The version names the byte encoding of
/// [`signature`]: changing the encoding needs a new one, so a signature over
/// the old bytes never verifies as one over the new.
const KEY_PURPOSE: &str = "files-v2";

/// Appends one field so that no other list of fields has the same bytes:
/// whether it is set, its length, then its bytes. Text in one field can never
/// be read as the start of another.
fn sign_field(mac: &mut Hmac<Sha256>, value: Option<&[u8]>) {
    let bytes = value.unwrap_or_default();
    mac.update(&[u8::from(value.is_some())]);
    mac.update(&(bytes.len() as u64).to_be_bytes());
    mac.update(bytes);
}

/// The signature. Every field is always written, in this order, set or not.
fn signature(ctx: &ServerContext, method: &str, path: &str, exp: u64, extras: &Extras) -> Vec<u8> {
    fn optional(text: &str) -> Option<&[u8]> {
        (!text.is_empty()).then_some(text.as_bytes())
    }
    let key = ctx.auth().derive_key(KEY_PURPOSE);
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("hmac key");
    sign_field(&mut mac, Some(method.as_bytes()));
    sign_field(&mut mac, Some(path.as_bytes()));
    sign_field(&mut mac, Some(&exp.to_be_bytes()));
    sign_field(&mut mac, optional(&extras.content_type));
    sign_field(&mut mac, optional(&extras.download_name));
    sign_field(&mut mac, optional(&extras.run_as));
    sign_field(&mut mac, Some(&[u8::from(extras.create_parents)]));
    mac.finalize().into_bytes().to_vec()
}

/// Refuses ASCII control characters in any text field. None has a use for
/// them, and the content type and download name become response headers.
fn check_text(method: &str, path: &str, extras: &Extras) -> Result<(), &'static str> {
    for (value, refusal) in [
        (method, "control character in method"),
        (path, "control character in path"),
        (&extras.content_type, "control character in content type"),
        (&extras.download_name, "control character in download name"),
        (&extras.run_as, "control character in run_as"),
    ] {
        if value.bytes().any(|b| b.is_ascii_control()) {
            return Err(refusal);
        }
    }
    Ok(())
}

/// Mints a signed URL for `method` on the absolute `path`. Fails when a field
/// holds a control character.
#[allow(clippy::too_many_arguments)]
pub fn sign(
    ctx: &ServerContext,
    method: &str,
    path: &str,
    expires_at: SystemTime,
    content_type: &str,
    download_name: &str,
    run_as: &str,
    create_parents: bool,
) -> Result<SignedUrl, &'static str> {
    let exp = expires_at
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let extras = Extras {
        content_type: content_type.to_owned(),
        download_name: download_name.to_owned(),
        run_as: run_as.to_owned(),
        create_parents,
    };
    check_text(method, path, &extras)?;
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(signature(ctx, method, path, exp, &extras));
    let mut url = format!(
        "{}?path={}&method={method}&exp={exp}",
        cua_proto::metadata::FILES_PATH,
        utf8_percent_encode(path, QUERY)
    );
    if !content_type.is_empty() {
        url.push_str(&format!("&ct={}", utf8_percent_encode(content_type, QUERY)));
    }
    if !download_name.is_empty() {
        url.push_str(&format!(
            "&dn={}",
            utf8_percent_encode(download_name, QUERY)
        ));
    }
    if !run_as.is_empty() {
        url.push_str(&format!("&ru={}", utf8_percent_encode(run_as, QUERY)));
    }
    if create_parents {
        url.push_str("&pp=1");
    }
    url.push_str(&format!("&sig={sig}"));
    Ok(SignedUrl {
        url_path: url,
        expires_at: UNIX_EPOCH + Duration::from_secs(exp),
    })
}

/// Why a signed request was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Missing or malformed parameters.
    BadRequest(&'static str),
    /// Expired.
    Expired,
    /// Wrong signature or method.
    Forbidden,
}

/// Verified parameters of a signed request.
#[derive(Debug)]
pub struct Verified {
    /// Absolute path.
    pub path: String,
    /// Response content type override.
    pub content_type: String,
    /// Download name override.
    pub download_name: String,
    /// Guest user to act as (empty: the agent's own identity).
    pub run_as: String,
    /// Create missing parent directories (uploads).
    pub create_parents: bool,
}

fn parse_query(uri: &Uri) -> HashMap<String, String> {
    uri.query()
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            let v = percent_encoding::percent_decode_str(&v.replace('+', "%20"))
                .decode_utf8()
                .ok()?
                .into_owned();
            Some((k.to_owned(), v))
        })
        .collect()
}

/// Verifies method, expiry and signature.
pub fn verify(ctx: &ServerContext, method: &Method, uri: &Uri) -> Result<Verified, Refusal> {
    let q = parse_query(uri);
    let path = q.get("path").ok_or(Refusal::BadRequest("missing path"))?;
    let signed_method = q
        .get("method")
        .ok_or(Refusal::BadRequest("missing method"))?;
    let exp: u64 = q
        .get("exp")
        .ok_or(Refusal::BadRequest("missing exp"))?
        .parse()
        .map_err(|_| Refusal::BadRequest("invalid exp"))?;
    let sig = q.get("sig").ok_or(Refusal::BadRequest("missing sig"))?;
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(sig)
        .map_err(|_| Refusal::Forbidden)?;
    let extras = Extras {
        content_type: q.get("ct").cloned().unwrap_or_default(),
        download_name: q.get("dn").cloned().unwrap_or_default(),
        run_as: q.get("ru").cloned().unwrap_or_default(),
        create_parents: q.get("pp").is_some_and(|v| v == "1"),
    };
    check_text(signed_method, path, &extras).map_err(Refusal::BadRequest)?;
    let expected = signature(ctx, signed_method, path, exp, &extras);
    if !crate::util::constant_time_eq(&sig, &expected) {
        return Err(Refusal::Forbidden);
    }
    let allowed = match signed_method.as_str() {
        "GET" => *method == Method::GET || *method == Method::HEAD,
        // A PUT URL also takes the multipart form upload.
        "PUT" => *method == Method::PUT || *method == Method::POST,
        _ => false,
    };
    if !allowed {
        return Err(Refusal::Forbidden);
    }
    if crate::util::unix_now() >= exp {
        return Err(Refusal::Expired);
    }
    Ok(Verified {
        path: path.clone(),
        content_type: extras.content_type,
        download_name: extras.download_name,
        run_as: extras.run_as,
        create_parents: extras.create_parents,
    })
}

fn text(status: StatusCode, message: impl Into<String>) -> Response {
    (status, message.into()).into_response()
}

fn status_to_http(status: &tonic::Status) -> StatusCode {
    let reason = crate::error::error_info(status)
        .map(|i| i.reason)
        .unwrap_or_default();
    if reason == ErrorReason::DiskFull as i32 {
        return StatusCode::INSUFFICIENT_STORAGE;
    }
    match status.code() {
        tonic::Code::NotFound => StatusCode::NOT_FOUND,
        tonic::Code::PermissionDenied => StatusCode::FORBIDDEN,
        tonic::Code::AlreadyExists | tonic::Code::FailedPrecondition => StatusCode::CONFLICT,
        tonic::Code::InvalidArgument => StatusCode::BAD_REQUEST,
        tonic::Code::ResourceExhausted => StatusCode::INSUFFICIENT_STORAGE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// State of the `/files` route: the server context and the filesystem state
/// (its helpers act as other users).
#[derive(Clone)]
pub struct FilesState {
    /// The server context (signing key, config).
    pub ctx: ServerContext,
    /// The filesystem service's state.
    pub fs: Arc<FsState>,
}

/// Most of a refused or partly read request body that is read and dropped
/// before answering, and for how long. Closing with unread bytes in the
/// socket makes the kernel reset the connection, which can destroy the
/// response before the client reads it. A longer or slower body can still
/// be reset. A client waiting on `Expect: 100-continue` has sent no body,
/// and reading would invite it to, so it is not drained.
const UNREAD_BODY_DRAIN_BYTES: usize = 8 << 20;
const UNREAD_BODY_DRAIN_TIME: Duration = Duration::from_secs(5);

/// The `/files` handler (any method).
pub async fn handle(
    State(state): State<FilesState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let mut body = body.into_data_stream();
    let response = serve(&state, &method, &uri, &headers, &mut body).await;
    if headers.contains_key(header::EXPECT) {
        return response;
    }
    let drain = async {
        let mut drained = 0;
        while drained <= UNREAD_BODY_DRAIN_BYTES {
            match body.next().await {
                Some(Ok(chunk)) => drained += chunk.len(),
                _ => break,
            }
        }
    };
    let _ = tokio::time::timeout(UNREAD_BODY_DRAIN_TIME, drain).await;
    response
}

async fn serve(
    state: &FilesState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &mut BodyDataStream,
) -> Response {
    let verified = match verify(&state.ctx, method, uri) {
        Ok(v) => v,
        Err(Refusal::BadRequest(m)) => return text(StatusCode::BAD_REQUEST, m),
        Err(Refusal::Expired) => return text(StatusCode::FORBIDDEN, "signed URL expired"),
        Err(Refusal::Forbidden) => return text(StatusCode::FORBIDDEN, "invalid signature"),
    };
    let acting = match state.fs.runas().acting(&verified.run_as).await {
        Ok(acting) => acting,
        Err(e) => return text(status_to_http(&e), e.message().to_owned()),
    };
    // `~` and relative paths cannot reach here: the path was resolved when
    // the URL was minted.
    let path = std::path::PathBuf::from(&verified.path);
    if *method == Method::PUT {
        return put(acting, path, &verified, body).await;
    }
    if *method == Method::POST {
        return post_multipart(acting, path, &verified, headers, body).await;
    }
    get(acting, path, &verified, headers, *method == Method::HEAD).await
}

/// Where an upload's bytes go: an atomic writer in this process, or a
/// `WriteFile` call to the helper of the user the URL acts as.
enum Sink {
    Local(Box<AtomicWriter>),
    Remote {
        tx: tokio::sync::mpsc::Sender<WriteFileRequest>,
        call: tokio::task::JoinHandle<Result<WriteFileResponse, tonic::Status>>,
    },
}

/// A refusal ready to send (boxed: a response is large).
type Failure = Box<Response>;

fn failure(status: &tonic::Status) -> Failure {
    Box::new(text(status_to_http(status), status.message().to_owned()))
}

impl Sink {
    async fn open(
        acting: Acting,
        path: std::path::PathBuf,
        verified: &Verified,
    ) -> Result<Sink, Failure> {
        match acting {
            Acting::Own(_) => {
                let target =
                    WriteTarget::new(path, WriteMode::Overwrite, 0, verified.create_parents);
                AtomicWriter::create(target)
                    .await
                    .map(|w| Sink::Local(Box::new(w)))
                    .map_err(|e| failure(&e))
            }
            Acting::Other(_, mut client) => {
                let (tx, rx) = tokio::sync::mpsc::channel::<WriteFileRequest>(8);
                tx.send(WriteFileRequest {
                    message: Some(WriteMessage::Header(WriteFileHeader {
                        path: path.display().to_string(),
                        mode: WriteMode::Overwrite as i32,
                        create_parents: verified.create_parents,
                        ..Default::default()
                    })),
                })
                .await
                .map_err(|_| {
                    Box::new(text(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "file helper is gone",
                    ))
                })?;
                let call = tokio::spawn(async move {
                    client
                        .write_file(tokio_stream::wrappers::ReceiverStream::new(rx))
                        .await
                        .map(tonic::Response::into_inner)
                });
                Ok(Sink::Remote { tx, call })
            }
        }
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        match self {
            Sink::Local(writer) => writer.write(bytes).await.map_err(|e| failure(&e)),
            Sink::Remote { tx, call } => {
                for piece in bytes.chunks(crate::config::MAX_CHUNK_BYTES as usize) {
                    let sent = tx
                        .send(WriteFileRequest {
                            message: Some(WriteMessage::Data(piece.to_vec())),
                        })
                        .await;
                    if sent.is_err() {
                        // The helper ended the call early: its status is
                        // the real reason.
                        return Err(match call.await {
                            Ok(Err(status)) => failure(&status),
                            _ => Box::new(text(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "file helper is gone",
                            )),
                        });
                    }
                }
                Ok(())
            }
        }
    }

    /// Publishes the file: its entry and digest.
    async fn finish(self) -> Result<(String, u64, String), Failure> {
        match self {
            Sink::Local(writer) => writer
                .finish(0, "")
                .await
                .map(|(entry, sha256)| (entry.path, entry.size, sha256))
                .map_err(|e| failure(&e)),
            Sink::Remote { tx, call } => {
                drop(tx);
                match call.await {
                    Ok(Ok(response)) => {
                        let entry = response.entry.unwrap_or_default();
                        Ok((entry.path, entry.size, response.sha256))
                    }
                    Ok(Err(status)) => Err(failure(&status)),
                    Err(_) => Err(Box::new(text(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "file helper is gone",
                    ))),
                }
            }
        }
    }

    /// Discards the partial file.
    async fn abort(self) {
        match self {
            Sink::Local(writer) => writer.abort().await,
            // Cancelling the call (not ending it) makes the helper drop the
            // partial file.
            Sink::Remote { tx, call } => {
                call.abort();
                drop(tx);
            }
        }
    }
}

async fn put(
    acting: Acting,
    path: std::path::PathBuf,
    verified: &Verified,
    stream: &mut BodyDataStream,
) -> Response {
    let mut sink = match Sink::open(acting, path, verified).await {
        Ok(sink) => sink,
        Err(response) => return *response,
    };
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                sink.abort().await;
                return text(StatusCode::BAD_REQUEST, format!("body: {e}"));
            }
        };
        if let Err(response) = sink.write(&chunk).await {
            sink.abort().await;
            return *response;
        }
    }
    match sink.finish().await {
        Ok((path, size, sha256)) => (
            StatusCode::CREATED,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "path": path, "size": size, "sha256": sha256 }).to_string(),
        )
            .into_response(),
        Err(response) => *response,
    }
}

/// `POST multipart/form-data` on a URL signed for `PUT`: the first file
/// part replaces the file, exactly like `PUT`.
async fn post_multipart(
    acting: Acting,
    path: std::path::PathBuf,
    verified: &Verified,
    headers: &HeaderMap,
    stream: &mut BodyDataStream,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let Some(boundary) = multipart::boundary(content_type) else {
        return text(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "POST to a signed URL takes multipart/form-data (or use PUT with a raw body)",
        );
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let shown = path.display().to_string();
    let mut reader = multipart::FirstFile::new(&boundary);
    let mut sink: Option<Sink> = None;
    let mut acting = Some(acting);
    let mut out = Vec::new();
    let mut done = false;
    while !done {
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                if let Some(sink) = sink {
                    sink.abort().await;
                }
                return text(StatusCode::BAD_REQUEST, format!("body: {e}"));
            }
        };
        out.clear();
        let progress = reader.feed(&chunk, &mut out);
        // The destination is opened when the file part begins, so a form
        // with no file never creates or touches anything.
        if sink.is_none() && reader.started() {
            match Sink::open(acting.take().expect("opened once"), path.clone(), verified).await {
                Ok(opened) => sink = Some(opened),
                Err(response) => return *response,
            }
        }
        if let Some(open) = sink.as_mut() {
            if !out.is_empty() {
                if let Err(response) = open.write(&out).await {
                    if let Some(sink) = sink {
                        sink.abort().await;
                    }
                    return *response;
                }
            }
        }
        match progress {
            Ok(multipart::Progress::More) => {}
            Ok(multipart::Progress::Done) => done = true,
            Err(error) => {
                if let Some(sink) = sink {
                    sink.abort().await;
                }
                return multipart_error(error);
            }
        }
    }
    if let Err(error) = reader.finish() {
        if let Some(sink) = sink {
            sink.abort().await;
        }
        return multipart_error(error);
    }
    let Some(sink) = sink else {
        return multipart_error(multipart::Error::NoFilePart);
    };
    match sink.finish().await {
        Ok((published, _, _)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!([{ "name": name, "path": if published.is_empty() { shown } else { published }, "type": "file" }])
                .to_string(),
        )
            .into_response(),
        Err(response) => *response,
    }
}

fn multipart_error(error: multipart::Error) -> Response {
    match error {
        multipart::Error::NoFilePart => text(
            StatusCode::BAD_REQUEST,
            "the multipart body has no file part (a part with a filename)",
        ),
        multipart::Error::Malformed(why) => text(
            StatusCode::BAD_REQUEST,
            format!("malformed multipart body: {why}"),
        ),
    }
}

/// Parses a single `bytes=` range against `len`.
fn parse_range(value: &str, len: u64) -> Option<(u64, u64)> {
    let spec = value.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let (start, end) = if start.is_empty() {
        let suffix: u64 = end.parse().ok()?;
        (len.saturating_sub(suffix), len.checked_sub(1)?)
    } else {
        let start: u64 = start.parse().ok()?;
        let end = if end.is_empty() {
            len.checked_sub(1)?
        } else {
            end.parse::<u64>().ok()?.min(len.checked_sub(1)?)
        };
        (start, end)
    };
    (start <= end && start < len).then_some((start, end))
}

async fn get(
    acting: Acting,
    path: std::path::PathBuf,
    verified: &Verified,
    headers: &HeaderMap,
    head: bool,
) -> Response {
    // Size (and existence) first, as the user the URL acts as.
    let mut remote = match acting {
        Acting::Own(_) => None,
        Acting::Other(_, client) => Some(client),
    };
    let len = match remote.as_mut() {
        None => match tokio::fs::metadata(&path).await {
            Ok(m) if m.is_dir() => return text(StatusCode::CONFLICT, "is a directory"),
            Ok(m) => m.len(),
            Err(e) => return *failure(&crate::error::io_status(&e, &path)),
        },
        Some(client) => {
            let stat = client
                .stat(StatRequest {
                    path: path.display().to_string(),
                    ..Default::default()
                })
                .await;
            match stat {
                Ok(r) => {
                    let entry = r.into_inner().entry.unwrap_or_default();
                    if entry.r#type == FileType::Directory as i32 {
                        return text(StatusCode::CONFLICT, "is a directory");
                    }
                    entry.size
                }
                Err(status) => return *failure(&status),
            }
        }
    };
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|v| parse_range(v, len));
    let (status, start, end) = match range {
        None => (StatusCode::OK, 0, len.saturating_sub(1)),
        Some(Some((s, e))) => (StatusCode::PARTIAL_CONTENT, s, e),
        Some(None) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .expect("response");
        }
    };
    let body_len = if len == 0 { 0 } else { end - start + 1 };
    let content_type = if verified.content_type.is_empty() {
        mime_guess::from_path(&path)
            .first_or_octet_stream()
            .essence_str()
            .to_owned()
    } else {
        verified.content_type.clone()
    };
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, body_len)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, no-store");
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
    }
    if !verified.download_name.is_empty() {
        let encoded = utf8_percent_encode(&verified.download_name, QUERY).to_string();
        if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{encoded}"))
        {
            builder = builder.header(header::CONTENT_DISPOSITION, value);
        }
    }
    if head || body_len == 0 {
        return builder.body(Body::empty()).expect("response");
    }
    if let Some(mut client) = remote {
        let stream = client
            .read_file(ReadFileRequest {
                path: path.display().to_string(),
                offset: start,
                length: body_len,
                ..Default::default()
            })
            .await;
        let stream = match stream {
            Ok(r) => r.into_inner(),
            Err(status) => return *failure(&status),
        };
        let bytes = stream.filter_map(|message| async move {
            match message {
                Ok(ReadFileResponse {
                    message: Some(ReadMessage::Chunk(chunk)),
                }) => Some(Ok(bytes::Bytes::from(chunk.data))),
                Ok(_) => None,
                Err(status) => Some(Err(std::io::Error::other(status.message().to_owned()))),
            }
        });
        return builder.body(Body::from_stream(bytes)).expect("response");
    }
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => return *failure(&crate::error::io_status(&e, &path)),
    };
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return text(StatusCode::INTERNAL_SERVER_ERROR, "seek failed");
    }
    let stream = tokio_util::io::ReaderStream::with_capacity(file.take(body_len), 256 * 1024);
    builder.body(Body::from_stream(stream)).expect("response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServerConfig;

    fn ctx() -> ServerContext {
        ServerContext::new(ServerConfig::default(), Some("tok".into()))
    }

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    #[test]
    fn signed_url_verifies_and_rejects_tampering() {
        let ctx = ctx();
        let signed = sign(
            &ctx,
            "GET",
            "/tmp/a b.png",
            SystemTime::now() + Duration::from_secs(60),
            "",
            "x.png",
            "",
            false,
        )
        .unwrap();
        let ok = verify(&ctx, &Method::GET, &uri(&signed.url_path)).unwrap();
        assert_eq!(ok.path, "/tmp/a b.png");
        assert_eq!(ok.download_name, "x.png");
        assert!(verify(&ctx, &Method::HEAD, &uri(&signed.url_path)).is_ok());
        assert_eq!(
            verify(&ctx, &Method::PUT, &uri(&signed.url_path)).unwrap_err(),
            Refusal::Forbidden
        );
        let tampered = signed.url_path.replace("a%20b.png", "etc");
        assert_eq!(
            verify(&ctx, &Method::GET, &uri(&tampered)).unwrap_err(),
            Refusal::Forbidden
        );
        let renamed = signed.url_path.replace("dn=x.png", "dn=y.png");
        assert_eq!(
            verify(&ctx, &Method::GET, &uri(&renamed)).unwrap_err(),
            Refusal::Forbidden
        );
        let unsigned = signed.url_path.split("&sig=").next().unwrap().to_owned();
        assert!(matches!(
            verify(&ctx, &Method::GET, &uri(&unsigned)),
            Err(Refusal::BadRequest(_))
        ));
        // Another token's signature does not verify.
        let other = ServerContext::new(ServerConfig::default(), Some("other".into()));
        assert_eq!(
            verify(&other, &Method::GET, &uri(&signed.url_path)).unwrap_err(),
            Refusal::Forbidden
        );
    }

    #[test]
    fn expired_url_is_refused_and_expiry_is_mandatory() {
        let ctx = ctx();
        let signed = sign(
            &ctx,
            "PUT",
            "/tmp/x",
            SystemTime::now() - Duration::from_secs(1),
            "",
            "",
            "",
            false,
        )
        .unwrap();
        assert_eq!(
            verify(&ctx, &Method::PUT, &uri(&signed.url_path)).unwrap_err(),
            Refusal::Expired
        );
        let no_exp = signed.url_path.replace("&exp=", "&e=");
        assert!(matches!(
            verify(&ctx, &Method::PUT, &uri(&no_exp)),
            Err(Refusal::BadRequest(_))
        ));
    }

    #[test]
    fn the_user_and_create_parents_are_signed_and_post_uses_a_put_url() {
        let ctx = ctx();
        let exp = SystemTime::now() + Duration::from_secs(60);
        let signed = sign(&ctx, "PUT", "/tmp/u", exp, "", "", "bob", true).unwrap();
        assert!(signed.url_path.contains("&ru=bob") && signed.url_path.contains("&pp=1"));
        let ok = verify(&ctx, &Method::PUT, &uri(&signed.url_path)).unwrap();
        assert_eq!((ok.run_as.as_str(), ok.create_parents), ("bob", true));
        // The same URL takes a multipart POST, but not a GET.
        assert!(verify(&ctx, &Method::POST, &uri(&signed.url_path)).is_ok());
        assert_eq!(
            verify(&ctx, &Method::GET, &uri(&signed.url_path)).unwrap_err(),
            Refusal::Forbidden
        );
        // Neither the user nor the flag can be changed, added or dropped.
        for tampered in [
            signed.url_path.replace("&ru=bob", "&ru=root"),
            signed.url_path.replace("&ru=bob", ""),
            signed.url_path.replace("&pp=1", ""),
        ] {
            assert_eq!(
                verify(&ctx, &Method::PUT, &uri(&tampered)).unwrap_err(),
                Refusal::Forbidden,
                "{tampered}"
            );
        }
        let plain = sign(&ctx, "PUT", "/tmp/u", exp, "", "", "", false).unwrap();
        let added = format!("{}&ru=root", plain.url_path.replace("&sig=", "&x=1&sig="));
        assert_eq!(
            verify(&ctx, &Method::PUT, &uri(&added)).unwrap_err(),
            Refusal::Forbidden,
            "a user cannot be added to a URL signed without one"
        );
        // A POST never works on a URL signed for GET.
        let get = sign(&ctx, "GET", "/tmp/u", exp, "", "", "", false).unwrap();
        assert_eq!(
            verify(&ctx, &Method::POST, &uri(&get.url_path)).unwrap_err(),
            Refusal::Forbidden
        );
    }

    fn later() -> SystemTime {
        SystemTime::now() + Duration::from_secs(60)
    }

    fn encode(sig: impl AsRef<[u8]>) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig)
    }

    /// The signature of the first format: fields ended by a newline, the
    /// optional ones left out when unset.
    fn v1_signature(ctx: &ServerContext, purpose: &str, fields: &[&str]) -> String {
        let key = ctx.auth().derive_key(purpose);
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
        for field in fields {
            mac.update(field.as_bytes());
            mac.update(b"\n");
        }
        encode(mac.finalize().into_bytes())
    }

    #[test]
    fn a_user_cannot_be_moved_into_the_download_name() {
        let ctx = ctx();
        let signed = sign(&ctx, "GET", "/tmp/a", later(), "", "", "bob", false).unwrap();
        assert!(verify(&ctx, &Method::GET, &uri(&signed.url_path)).is_ok());
        // The same bytes under the first format: `run_as=bob` as text of the
        // name, and no user.
        for dn in ["%0Arun_as%3Dbob", "%0Arun_as=bob", "run_as%3Dbob", "bob"] {
            let moved = signed.url_path.replace("&ru=bob", &format!("&dn={dn}"));
            assert_ne!(moved, signed.url_path);
            assert!(verify(&ctx, &Method::GET, &uri(&moved)).is_err(), "{moved}");
        }
        let stripped = signed.url_path.replace("&ru=bob", "");
        assert_eq!(
            verify(&ctx, &Method::GET, &uri(&stripped)).unwrap_err(),
            Refusal::Forbidden
        );
        let emptied = signed.url_path.replace("&ru=bob", "&ru=");
        assert_eq!(
            verify(&ctx, &Method::GET, &uri(&emptied)).unwrap_err(),
            Refusal::Forbidden
        );
    }

    #[test]
    fn a_download_name_cannot_add_a_user_or_a_flag() {
        let ctx = ctx();
        for name in ["x\nrun_as=root", "\nrun_as=root", "x\ncreate_parents=1"] {
            assert!(sign(&ctx, "GET", "/tmp/a", later(), "", name, "", false).is_err());
        }
        // Without the newline the name can be signed, and stays a name.
        let name = "xrun_as=root";
        let signed = sign(&ctx, "GET", "/tmp/a", later(), "", name, "", false).unwrap();
        let ok = verify(&ctx, &Method::GET, &uri(&signed.url_path)).unwrap();
        assert_eq!((ok.download_name.as_str(), ok.run_as.as_str()), (name, ""));
        let split = signed.url_path.replace("dn=xrun_as%3Droot", "dn=x&ru=root");
        assert_ne!(split, signed.url_path);
        assert_eq!(
            verify(&ctx, &Method::GET, &uri(&split)).unwrap_err(),
            Refusal::Forbidden
        );
    }

    #[test]
    fn no_two_field_lists_share_a_signature() {
        // The same text split differently over neighbouring fields.
        let ctx = ctx();
        let extras = |ct: &str, dn: &str, ru: &str, pp: bool| Extras {
            content_type: ct.into(),
            download_name: dn.into(),
            run_as: ru.into(),
            create_parents: pp,
        };
        let cases = [
            ("GET", "/a", extras("", "", "", false)),
            ("GET", "/a", extras("", "", "", true)),
            ("GET", "/a", extras("ab", "", "", false)),
            ("GET", "/a", extras("a", "b", "", false)),
            ("GET", "/a", extras("", "ab", "", false)),
            ("GET", "/a", extras("", "a", "b", false)),
            ("GET", "/a", extras("", "", "ab", false)),
            ("GET", "/a", extras("", "\nrun_as=ab", "", false)),
            ("GET", "/aab", extras("", "", "", false)),
            ("GET/a", "", extras("", "", "", false)),
        ];
        let mut seen = std::collections::HashSet::new();
        for (method, path, extras) in &cases {
            assert!(
                seen.insert(signature(&ctx, method, path, 7, extras)),
                "{method} {path} {extras:?}"
            );
        }
    }

    #[test]
    fn control_characters_are_refused_when_signing_and_when_verifying() {
        let ctx = ctx();
        for byte in (0u8..=0x1f).chain([0x7f]) {
            let bad = format!("a{}b", char::from(byte));
            for (path, ct, dn, ru) in [
                (format!("/tmp/{bad}"), "", "", ""),
                ("/tmp/a".into(), bad.as_str(), "", ""),
                ("/tmp/a".into(), "", bad.as_str(), ""),
                ("/tmp/a".into(), "", "", bad.as_str()),
            ] {
                assert!(
                    sign(&ctx, "GET", &path, later(), ct, dn, ru, false).is_err(),
                    "{byte:#x}"
                );
                // Even under a signature that is right for these fields.
                let extras = Extras {
                    content_type: ct.into(),
                    download_name: dn.into(),
                    run_as: ru.into(),
                    create_parents: false,
                };
                let exp = crate::util::unix_now() + 60;
                let encoded = |text: &str| utf8_percent_encode(text, QUERY).to_string();
                let url = format!(
                    "/files?path={}&method=GET&exp={exp}&ct={}&dn={}&ru={}&sig={}",
                    encoded(&path),
                    encoded(ct),
                    encoded(dn),
                    encoded(ru),
                    encode(signature(&ctx, "GET", &path, exp, &extras)),
                );
                assert!(
                    matches!(
                        verify(&ctx, &Method::GET, &uri(&url)),
                        Err(Refusal::BadRequest(_))
                    ),
                    "{url}"
                );
            }
        }
    }

    #[test]
    fn signatures_of_the_first_format_are_refused() {
        let ctx = ctx();
        let exp = (crate::util::unix_now() + 60).to_string();
        // Neither under the first key nor under the current one.
        for purpose in ["files-v1", KEY_PURPOSE] {
            let plain = v1_signature(&ctx, purpose, &["GET", "/tmp/a", &exp, "", ""]);
            let url = format!("/files?path=%2Ftmp%2Fa&method=GET&exp={exp}&sig={plain}");
            assert_eq!(
                verify(&ctx, &Method::GET, &uri(&url)).unwrap_err(),
                Refusal::Forbidden
            );
            let user = v1_signature(
                &ctx,
                purpose,
                &["GET", "/tmp/a", &exp, "", "", "run_as=bob"],
            );
            for rest in ["&ru=bob", "&dn=%0Arun_as%3Dbob"] {
                let url = format!("/files?path=%2Ftmp%2Fa&method=GET&exp={exp}{rest}&sig={user}");
                assert!(verify(&ctx, &Method::GET, &uri(&url)).is_err(), "{url}");
            }
        }
    }

    #[test]
    fn every_field_survives_the_round_trip() {
        let ctx = ctx();
        let get = sign(
            &ctx,
            "GET",
            "/tmp/r\u{e9}sum\u{e9} &=%.pdf",
            later(),
            "text/plain; charset=utf-8",
            "r\u{e9}sum\u{e9} \"1\".pdf",
            "bob",
            false,
        )
        .unwrap();
        for method in [Method::GET, Method::HEAD] {
            let ok = verify(&ctx, &method, &uri(&get.url_path)).unwrap();
            assert_eq!(ok.path, "/tmp/r\u{e9}sum\u{e9} &=%.pdf");
            assert_eq!(ok.content_type, "text/plain; charset=utf-8");
            assert_eq!(ok.download_name, "r\u{e9}sum\u{e9} \"1\".pdf");
            assert_eq!((ok.run_as.as_str(), ok.create_parents), ("bob", false));
        }
        let put = sign(&ctx, "PUT", "/tmp/up", later(), "", "", "", true).unwrap();
        for method in [Method::PUT, Method::POST] {
            let ok = verify(&ctx, &method, &uri(&put.url_path)).unwrap();
            assert_eq!((ok.path.as_str(), ok.create_parents), ("/tmp/up", true));
        }
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_range("bytes=90-", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=50-500", 100), Some((50, 99)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=0-1,5-6", 100), None);
    }
}
