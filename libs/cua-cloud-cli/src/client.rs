// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! HTTP, SSE, and WebSocket (`http/1.1` ALPN) client for the Cua Cloud `/v1` API.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use http::header::{ACCEPT, AUTHORIZATION, HeaderValue};
use reqwest::{Client, Method, Response};
use rustls::RootCertStore;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};
use url::Url;

use crate::error::{CliError, Result};

pub const WS_SUBPROTOCOL_ATTACH: &str = "cua.attach.v1";
pub const WS_SUBPROTOCOL_PORTFORWARD: &str = "cua.portforward.v1";

/// Maximum size of a single WebSocket binary payload frame (`1 MiB`).
pub const WS_MAX_FRAME_BYTES: usize = 1024 * 1024;

/// A dedicated macOS environment returned by `/v1/envs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Env {
    pub env_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub display: String,
    #[serde(default)]
    pub desktop_profile: String,
    #[serde(default)]
    pub size: String,
    #[serde(default)]
    pub network: String,
    #[serde(default)]
    pub published_ports: Vec<u16>,
    #[serde(default)]
    pub cpus_milli: u32,
    #[serde(default)]
    pub memory_mb: u32,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum EnvListPayload {
    Wrapped { envs: Vec<Env> },
    Bare(Vec<Env>),
}

/// Request body for `POST /v1/envs`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreateEnvRequest {
    pub image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish_ports: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus_milli: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
}

/// Optional per-environment overrides embedded inside `POST /v1/envs/fork`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForkTemplate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish_ports: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus_milli: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
}

impl ForkTemplate {
    pub fn is_empty(&self) -> bool {
        self.display.is_none()
            && self.size.is_none()
            && self.desktop_profile.is_none()
            && self.viewer.is_none()
            && self.network.is_none()
            && self.publish_ports.is_empty()
            && self.disk_gb.is_none()
            && self.cpus_milli.is_none()
            && self.memory_mb.is_none()
    }
}

/// Request body for `POST /v1/envs/fork`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForkEnvsRequest {
    pub image: String,
    pub count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<ForkTemplate>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_or_nothing: bool,
}

/// Per-item error entry returned by `POST /v1/envs/fork`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ForkItemError {
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub message: String,
}

/// JSON response for `POST /v1/envs/fork`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ForkEnvsResponse {
    #[serde(default)]
    pub envs: Vec<Env>,
    #[serde(default)]
    pub errors: Vec<ForkItemError>,
}

/// Response for `DELETE /v1/envs/{ref}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteEnvResponse {
    pub env_id: String,
    pub status: String,
}

/// Request body for `POST /v1/envs/{ref}/exec`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_vars: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
}

/// Response for `POST /v1/envs/{ref}/exec`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecResponse {
    pub exit_code: i32,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub encoding: String,
}

/// Request body for `POST /v1/envs/{ref}/snapshots`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prewarm: Option<u32>,
}

/// Request body for `POST /v1/envs/{ref}/commit`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommitRequest {
    pub image: String,
}

/// Image metadata returned by snapshot and commit endpoints.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageInfo {
    pub handle: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub digest: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_env: Option<String>,
}

/// Response for `POST /v1/envs/{ref}/snapshots` and `/commit`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SnapshotResponse {
    pub image: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prewarm: Option<serde_json::Value>,
}

/// A parsed Server-Sent Event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental SSE parser for chunked HTTP responses.
///
/// Raw bytes are buffered up to each `\n` boundary before UTF-8 decoding so
/// multi-byte characters split across TCP chunks are never corrupted.
#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: Option<String>,
    data_lines: Vec<String>,
}

impl SseParser {
    /// Feed newly received UTF-8 text and return every completed SSE event.
    pub fn push(&mut self, chunk: &str) -> Vec<SseEvent> {
        self.push_bytes(chunk.as_bytes())
    }

    /// Feed newly received raw bytes and return every completed SSE event.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut raw_line: Vec<u8> = self.buf.drain(..=pos).collect();
            if raw_line.last() == Some(&b'\n') {
                raw_line.pop();
            }
            if raw_line.last() == Some(&b'\r') {
                raw_line.pop();
            }
            let line = String::from_utf8_lossy(&raw_line);
            self.process_line(&line, &mut out);
        }
        out
    }

    /// Flush any remaining buffered line at EOF.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let mut raw_line = std::mem::take(&mut self.buf);
            if raw_line.last() == Some(&b'\r') {
                raw_line.pop();
            }
            let line = String::from_utf8_lossy(&raw_line);
            self.process_line(&line, &mut out);
        }
        if !self.data_lines.is_empty() {
            out.push(SseEvent {
                event: self.event.take(),
                data: self.data_lines.join("\n"),
            });
            self.data_lines.clear();
        }
        out
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if !self.data_lines.is_empty() || self.event.is_some() {
                out.push(SseEvent {
                    event: self.event.take(),
                    data: self.data_lines.join("\n"),
                });
                self.data_lines.clear();
            }
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => self.data_lines.push(value.to_string()),
            _ => {}
        }
    }
}

/// Validate `Idempotency-Key` (`^[A-Za-z0-9_-]{16,128}$`).
pub fn validate_idempotency_key(key: &str) -> Result<()> {
    let valid = (16..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid {
        return Err(CliError::InvalidArg(
            "invalid --idempotency-key: must be 16 to 128 ASCII letters, digits, '_' or '-'"
                .to_string(),
        ));
    }
    Ok(())
}

/// Percent-encode a single URL path segment (RFC 3986 unreserved characters kept raw).
pub fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Return the shared `rustls` crypto provider (`ring`, matching `reqwest` `0.12`
/// without requiring CMake/NASM toolchains on release targets).
#[allow(deprecated)]
pub fn default_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Build the `rustls::ClientConfig` used for WebSocket upgrades, forcing `http/1.1` ALPN.
///
/// The `/v1/envs/{ref}/attach` and `/v1/envs/{ref}/ports/{port}` routes return
/// `426 Upgrade Required` if negotiated over `h2`.
pub fn websocket_tls_config() -> rustls::ClientConfig {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    let mut config =
        rustls::ClientConfig::builder_with_provider(Arc::new(default_crypto_provider()))
            .with_safe_default_protocol_versions()
            .expect("ring provider supports default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

/// Convert an `https://` or `http://` API base URL and path into a `wss://` or `ws://` URL.
pub fn build_ws_url(base_url: &str, path: &str) -> Result<String> {
    let mut parsed = Url::parse(&format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    ))
    .map_err(|e| CliError::InvalidArg(format!("invalid WebSocket URL: {e}")))?;
    match parsed.scheme() {
        "https" => parsed
            .set_scheme("wss")
            .map_err(|_| CliError::General("failed to set wss scheme".to_string()))?,
        "http" => parsed
            .set_scheme("ws")
            .map_err(|_| CliError::General("failed to set ws scheme".to_string()))?,
        other => {
            return Err(CliError::InvalidArg(format!(
                "unsupported base URL scheme '{other}' for WebSocket"
            )));
        }
    }
    Ok(parsed.to_string())
}

/// Build an authenticated WebSocket upgrade request with NO browser `Origin` header,
/// `Authorization: Bearer` header only, and the exact declared subprotocol.
pub fn build_ws_request(
    ws_url: &str,
    bearer_token: &str,
    subprotocol: &str,
) -> Result<http::Request<()>> {
    let mut req = ws_url
        .into_client_request()
        .map_err(|e| CliError::InvalidArg(format!("invalid WebSocket request: {e}")))?;
    let auth_val = HeaderValue::from_str(&format!("Bearer {bearer_token}"))
        .map_err(|e| CliError::Auth(format!("invalid bearer token characters: {e}")))?;
    req.headers_mut().insert(AUTHORIZATION, auth_val);
    let proto_val = HeaderValue::from_str(subprotocol)
        .map_err(|e| CliError::InvalidArg(format!("invalid subprotocol: {e}")))?;
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", proto_val);
    req.headers_mut().remove("Origin");
    Ok(req)
}

/// Client for the frozen Cua Cloud `/v1` API.
#[derive(Clone)]
pub struct CloudClient {
    http: Client,
    base_url: String,
    bearer_token: String,
}

impl std::fmt::Debug for CloudClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudClient")
            .field("http", &self.http)
            .field("base_url", &self.base_url)
            .field("bearer_token", &"[REDACTED]")
            .finish()
    }
}

impl CloudClient {
    pub fn new(base_url: String, bearer_token: String) -> Result<Self> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .user_agent(format!("cua/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| CliError::Transport(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            bearer_token,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn bearer_token(&self) -> &str {
        &self.bearer_token
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    pub async fn list_envs(&self, display: Option<&str>) -> Result<Vec<Env>> {
        let mut path = "/v1/envs".to_string();
        if let Some(d) = display {
            path.push_str(&format!("?display={}", encode_path_segment(d)));
        }
        let payload: EnvListPayload = self
            .send_json(Method::GET, &path, None::<&()>, None)
            .await?;
        Ok(match payload {
            EnvListPayload::Wrapped { envs } => envs,
            EnvListPayload::Bare(envs) => envs,
        })
    }

    pub async fn create_env(
        &self,
        req: &CreateEnvRequest,
        idempotency_key: Option<&str>,
    ) -> Result<Env> {
        self.send_json(Method::POST, "/v1/envs", Some(req), idempotency_key)
            .await
    }

    pub async fn fork_envs(
        &self,
        req: &ForkEnvsRequest,
        idempotency_key: Option<&str>,
    ) -> Result<ForkEnvsResponse> {
        self.send_json(Method::POST, "/v1/envs/fork", Some(req), idempotency_key)
            .await
    }

    pub async fn fork_envs_stream<F>(&self, req: &ForkEnvsRequest, on_event: F) -> Result<()>
    where
        F: FnMut(SseEvent) -> Result<()>,
    {
        self.send_sse(Method::POST, "/v1/envs/fork", req, on_event)
            .await
    }

    pub async fn delete_env(&self, env_ref: &str) -> Result<DeleteEnvResponse> {
        let path = format!("/v1/envs/{}", encode_path_segment(env_ref));
        self.send_json(Method::DELETE, &path, None::<&()>, None)
            .await
    }

    pub async fn exec(&self, env_ref: &str, req: &ExecRequest) -> Result<ExecResponse> {
        let path = format!("/v1/envs/{}/exec", encode_path_segment(env_ref));
        self.send_json(Method::POST, &path, Some(req), None).await
    }

    pub async fn exec_stream<F>(&self, env_ref: &str, req: &ExecRequest, on_event: F) -> Result<()>
    where
        F: FnMut(SseEvent) -> Result<()>,
    {
        let path = format!("/v1/envs/{}/exec", encode_path_segment(env_ref));
        self.send_sse(Method::POST, &path, req, on_event).await
    }

    pub async fn snapshot(
        &self,
        env_ref: &str,
        req: &SnapshotRequest,
        idempotency_key: Option<&str>,
    ) -> Result<SnapshotResponse> {
        let path = format!("/v1/envs/{}/snapshots", encode_path_segment(env_ref));
        self.send_json(Method::POST, &path, Some(req), idempotency_key)
            .await
    }

    pub async fn commit(
        &self,
        env_ref: &str,
        req: &CommitRequest,
        idempotency_key: Option<&str>,
    ) -> Result<SnapshotResponse> {
        let path = format!("/v1/envs/{}/commit", encode_path_segment(env_ref));
        self.send_json(Method::POST, &path, Some(req), idempotency_key)
            .await
    }

    pub async fn connect_ws(
        &self,
        path: &str,
        subprotocol: &str,
    ) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
        let ws_url = build_ws_url(&self.base_url, path)?;
        let req = build_ws_request(&ws_url, &self.bearer_token, subprotocol)?;
        let connector = if ws_url.starts_with("wss://") {
            Some(Connector::Rustls(Arc::new(websocket_tls_config())))
        } else {
            None
        };
        let (stream, _resp) = connect_async_tls_with_config(req, None, false, connector)
            .await
            .map_err(|e| match e {
                tokio_tungstenite::tungstenite::Error::Http(resp) => {
                    let status = resp.status().as_u16();
                    let rid = resp
                        .headers()
                        .get("x-request-id")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let ra = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let body = resp
                        .body()
                        .as_deref()
                        .map(|b| String::from_utf8_lossy(b).into_owned())
                        .unwrap_or_default();
                    CliError::from_http_response(status, &body, rid, ra)
                }
                other => CliError::Transport(format!("WebSocket connection failed: {other}")),
            })?;
        Ok(stream)
    }

    async fn send_json<B: Serialize + ?Sized, R: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
        idempotency_key: Option<&str>,
    ) -> Result<R> {
        let url = format!("{}{}", self.base_url, path);
        let mut builder = self
            .http
            .request(method, &url)
            .bearer_auth(&self.bearer_token)
            .header(ACCEPT, "application/json");
        if let Some(key) = idempotency_key {
            validate_idempotency_key(key)?;
            builder = builder.header("Idempotency-Key", key);
        }
        if let Some(payload) = body {
            builder = builder.json(payload);
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| CliError::Transport(format!("request to {url} failed: {e}")))?;
        let resp = check_response(resp).await?;
        resp.json::<R>()
            .await
            .map_err(|e| CliError::Transport(format!("invalid JSON response from {path}: {e}")))
    }

    async fn send_sse<B: Serialize + ?Sized, F>(
        &self,
        method: Method,
        path: &str,
        body: &B,
        mut on_event: F,
    ) -> Result<()>
    where
        F: FnMut(SseEvent) -> Result<()>,
    {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .request(method, &url)
            .bearer_auth(&self.bearer_token)
            .header(ACCEPT, "text/event-stream")
            .json(body)
            .send()
            .await
            .map_err(|e| CliError::Transport(format!("request to {url} failed: {e}")))?;
        let resp = check_response(resp).await?;
        let mut parser = SseParser::default();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|e| CliError::Transport(format!("stream read error: {e}")))?;
            for ev in parser.push_bytes(&chunk) {
                on_event(ev)?;
            }
        }
        for ev in parser.finish() {
            on_event(ev)?;
        }
        Ok(())
    }
}

async fn check_response(resp: Response) -> Result<Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    let rid = resp
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = resp.text().await.unwrap_or_default();
    Err(CliError::from_http_response(
        status,
        &body,
        rid,
        retry_after,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn websocket_tls_forces_http11_alpn() {
        let cfg = websocket_tls_config();
        assert_eq!(cfg.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }

    #[test]
    fn ws_url_and_request_headers_match_contract() {
        let ws = build_ws_url("https://acme.mac.cua.sh/", "/v1/envs/eval-1/attach").unwrap();
        assert_eq!(ws, "wss://acme.mac.cua.sh/v1/envs/eval-1/attach");
        assert!(!ws.contains("token"));

        let req = build_ws_request(&ws, "secret-jwt", WS_SUBPROTOCOL_ATTACH).unwrap();
        assert_eq!(
            req.headers().get(AUTHORIZATION).unwrap().to_str().unwrap(),
            "Bearer secret-jwt"
        );
        assert_eq!(
            req.headers()
                .get("Sec-WebSocket-Protocol")
                .unwrap()
                .to_str()
                .unwrap(),
            "cua.attach.v1"
        );
        assert!(req.headers().get("Origin").is_none());
    }

    #[test]
    fn idempotency_key_validation() {
        assert!(validate_idempotency_key("abcdefghijklmnop").is_ok());
        assert!(validate_idempotency_key("Abc_123-456789012345").is_ok());
        assert!(validate_idempotency_key("too-short").is_err());
        assert!(validate_idempotency_key(&"a".repeat(129)).is_err());
        assert!(validate_idempotency_key("invalid key with spaces!").is_err());
    }

    #[test]
    fn sse_parser_handles_chunk_boundaries_and_multiline_data() {
        let mut p = SseParser::default();
        assert!(p.push(": keepalive\nevent: std").is_empty());
        let events = p.push("out\ndata: hello\ndata: world\r\n\r\nevent: exit\ndata: 0");
        assert_eq!(
            events,
            vec![SseEvent {
                event: Some("stdout".into()),
                data: "hello\nworld".into(),
            }]
        );
        let tail = p.finish();
        assert_eq!(
            tail,
            vec![SseEvent {
                event: Some("exit".into()),
                data: "0".into(),
            }]
        );
    }

    #[test]
    fn sse_parser_preserves_multibyte_utf8_split_across_chunks() {
        let payload = "event: stdout\ndata: café 日本語 🚀\n\n".as_bytes();
        let mut parser = SseParser::default();
        let mut events = Vec::new();
        for byte in payload {
            events.extend(parser.push_bytes(std::slice::from_ref(byte)));
        }
        events.extend(parser.finish());
        assert_eq!(
            events,
            vec![SseEvent {
                event: Some("stdout".into()),
                data: "café 日本語 🚀".into(),
            }]
        );
    }

    #[test]
    fn cloud_client_debug_redacts_bearer_token() {
        let client = CloudClient::new(
            "https://acme.mac.cua.sh".into(),
            "super-secret-bearer-token".into(),
        )
        .unwrap();
        let rendered = format!("{client:?}");
        assert!(!rendered.contains("super-secret-bearer-token"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("https://acme.mac.cua.sh"));
    }

    #[test]
    fn encode_path_segment_escapes_reserved_chars() {
        assert_eq!(encode_path_segment("eval-1_a.b~"), "eval-1_a.b~");
        assert_eq!(
            encode_path_segment("../secret?x=1#y"),
            "..%2Fsecret%3Fx%3D1%23y"
        );
    }

    async fn read_http_request(sock: &mut TcpStream) -> String {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let mut expected_total: Option<usize> = None;
        loop {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if expected_total.is_none()
                && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let header_end = pos + 4;
                let headers = String::from_utf8_lossy(&raw[..header_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                expected_total = Some(header_end + content_len);
            }
            if let Some(total) = expected_total
                && raw.len() >= total
            {
                break;
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    #[tokio::test]
    async fn create_env_sends_auth_idempotency_key_and_json_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let raw = read_http_request(&mut sock).await;
            let body = r#"{"env_id":"env-01j9x7k2m4n6p8q0r2s4t6v8w0","name":"eval-1","image":"macos-tahoe-desktop","status":"ready","display":"desktop","size":"m","created_at":"2026-12-19T18:00:00Z"}"#;
            let resp = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            raw
        });

        let client = CloudClient::new(format!("http://{addr}"), "test-jwt".into()).unwrap();
        let created = client
            .create_env(
                &CreateEnvRequest {
                    image: "macos-tahoe-desktop".into(),
                    name: Some("eval-1".into()),
                    display: Some("desktop".into()),
                    ..Default::default()
                },
                Some("idem-key-12345678"),
            )
            .await
            .unwrap();
        assert_eq!(created.env_id, "env-01j9x7k2m4n6p8q0r2s4t6v8w0");

        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("POST /v1/envs HTTP/1.1\r\n"));
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("authorization: bearer test-jwt")
        );
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("idempotency-key: idem-key-12345678")
        );
        assert!(raw_req.contains(r#""image":"macos-tahoe-desktop""#));
    }

    #[tokio::test]
    async fn exec_stream_reads_sse_events() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let raw = read_http_request(&mut sock).await;
            let body = "event: stdout\ndata: {\"data\":\"hi\"}\n\nevent: exit\ndata: {\"exit_code\":0}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            raw
        });

        let client = CloudClient::new(format!("http://{addr}"), "jwt".into()).unwrap();
        let mut seen = Vec::new();
        client
            .exec_stream(
                "eval-1",
                &ExecRequest {
                    argv: vec!["echo".into(), "hi".into()],
                    env_vars: BTreeMap::new(),
                    cwd: None,
                    timeout_seconds: None,
                    context: None,
                    encoding: None,
                },
                |ev| {
                    seen.push(ev);
                    Ok(())
                },
            )
            .await
            .unwrap();
        let raw_req = server.await.unwrap();
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("accept: text/event-stream")
        );
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].event.as_deref(), Some("stdout"));
        assert_eq!(seen[1].event.as_deref(), Some("exit"));
    }
}
