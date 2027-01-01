//! Raw HTTP to the spacesd's port, with the client's own credentials.
//!
//! cua-spacesd serves a few plain HTTP routes next to gRPC on the same
//! port, most importantly streamable-HTTP MCP at `/mcp` (the cua-driver tool
//! registry, including the typed-envelope extension). [`SpacesdClient::http`]
//! sends one request there through the same endpoint, path prefix and
//! authentication the gRPC channel uses: the env token as `authorization`
//! (or, through a gateway, the gateway bearer with the env token moved to
//! `x-cua-env-authorization`). Callers cannot
//! set or override those headers.

use std::time::Duration;

use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, Request, header};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};

use crate::{
    SpacesdClient,
    connector::ProxyConnector,
    error::{Error, Result},
    transport::{ENV_TOKEN_HEADER, HeaderInjector, ensure_crypto_provider},
};

/// Default cap on a response body.
pub const DEFAULT_HTTP_RESPONSE_LIMIT: usize = 16 * 1024 * 1024;
/// Largest request body [`SpacesdClient::http`] sends.
pub const MAX_HTTP_REQUEST_BYTES: usize = 16 * 1024 * 1024;
/// Timeout when the caller sets none.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Headers the client owns; a caller-supplied copy is rejected.
const RESERVED: &[&str] = &[
    "authorization",
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    ENV_TOKEN_HEADER,
    cua_proto::metadata::PRINCIPAL_BIN,
];

pub(crate) type HttpClient = Client<hyper_rustls::HttpsConnector<ProxyConnector>, Full<Bytes>>;

/// One HTTP request to the spacesd.
#[derive(Clone, Default)]
pub struct HttpCall {
    /// Method, for example `POST`.
    pub method: String,
    /// Absolute path (with an optional query) under the endpoint, for example
    /// `/mcp`. Never a URL.
    pub path: String,
    /// Extra headers, in order; duplicates are kept.
    pub headers: Vec<(String, String)>,
    /// Request body.
    pub body: Vec<u8>,
    /// Whole-request timeout; [`DEFAULT_HTTP_TIMEOUT`] when unset.
    pub timeout: Option<Duration>,
    /// Response body cap; [`DEFAULT_HTTP_RESPONSE_LIMIT`] when unset.
    pub max_response_bytes: Option<usize>,
}

/// Without what may be a secret: header values, the query and the body.
impl std::fmt::Debug for HttpCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self.path.split_once('?').map_or(&*self.path, |(p, _)| p);
        f.debug_struct("HttpCall")
            .field("method", &self.method)
            .field("path", &path)
            .field("headers", &names(&self.headers))
            .field("body_bytes", &self.body.len())
            .field("timeout", &self.timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

fn names(headers: &[(String, String)]) -> Vec<&str> {
    headers.iter().map(|(name, _)| name.as_str()).collect()
}

/// The spacesd's answer.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpReply {
    /// Status code.
    pub status: u16,
    /// Response headers, in order; duplicates are kept.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Vec<u8>,
}

/// Without what may be a secret: header values and the body.
impl std::fmt::Debug for HttpReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpReply")
            .field("status", &self.status)
            .field("headers", &names(&self.headers))
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

pub(crate) fn build_client(connect_timeout: Duration) -> Result<HttpClient> {
    ensure_crypto_provider();
    let http = ProxyConnector::new(connect_timeout, None);
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(crate::tls::client_config()?)
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    Ok(Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(60))
        .build(https))
}

fn validate(call: &HttpCall) -> Result<(Method, Vec<(HeaderName, HeaderValue)>)> {
    let method = Method::from_bytes(call.method.as_bytes())
        .map_err(|_| Error::Protocol("invalid HTTP method".into()))?;
    if !call.path.starts_with('/') || call.path.starts_with("//") || call.path.contains("://") {
        return Err(Error::Protocol(
            "HTTP path must be an absolute path under the endpoint".into(),
        ));
    }
    if call.body.len() > MAX_HTTP_REQUEST_BYTES {
        return Err(Error::Protocol("HTTP request body is too large".into()));
    }
    let mut headers = Vec::with_capacity(call.headers.len());
    for (name, value) in &call.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| Error::Protocol("invalid HTTP header name".into()))?;
        if RESERVED.contains(&name.as_str()) {
            return Err(Error::Protocol(format!(
                "header {name} is set by the client and cannot be overridden"
            )));
        }
        let value = HeaderValue::from_str(value)
            .map_err(|_| Error::Protocol("invalid HTTP header value".into()))?;
        headers.push((name, value));
    }
    Ok((method, headers))
}

impl SpacesdClient {
    /// Sends one HTTP request to the spacesd (for example streamable-HTTP
    /// MCP at `/mcp`) with this client's endpoint and credentials.
    ///
    /// Not retried: the caller decides whether a request is idempotent. A
    /// response over the size limit fails without returning its contents.
    pub async fn http(&self, call: HttpCall) -> Result<HttpReply> {
        let (method, headers) = validate(&call)?;
        let options = &self.inner.options;
        let url = options.endpoint.http_url(&call.path);
        let mut request = Request::builder()
            .method(method)
            .uri(&url)
            .body(Full::new(Bytes::from(call.body)))
            .map_err(|e| Error::Protocol(format!("invalid HTTP request: {e}")))?;
        for (name, value) in headers {
            request.headers_mut().append(name, value);
        }
        let injector = HeaderInjector::new(&options.channel_config())?;
        let client = self.http_client()?;
        let limit = call
            .max_response_bytes
            .unwrap_or(DEFAULT_HTTP_RESPONSE_LIMIT);
        let timeout = call.timeout.unwrap_or(DEFAULT_HTTP_TIMEOUT);
        let exchange = async {
            injector
                .apply(&mut request)
                .await
                .map_err(|e| Error::Transport(e.to_string()))?;
            let response = client
                .request(request)
                .await
                .map_err(|e| Error::Transport(e.to_string()))?;
            if let Some(length) = response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<usize>().ok())
                && length > limit
            {
                return Err(Error::Protocol(
                    "HTTP response exceeds the configured size limit".into(),
                ));
            }
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
                .collect();
            let body = Limited::new(response.into_body(), limit)
                .collect()
                .await
                .map_err(|e| {
                    if e.is::<LengthLimitError>() {
                        Error::Protocol("HTTP response exceeds the configured size limit".into())
                    } else {
                        Error::Transport(format!("the HTTP response broke off: {e}"))
                    }
                })?
                .to_bytes()
                .to_vec();
            Ok(HttpReply {
                status,
                headers,
                body,
            })
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| Error::Timeout(timeout))?
    }

    fn http_client(&self) -> Result<HttpClient> {
        if let Some(client) = self.inner.http.get() {
            return Ok(client.clone());
        }
        let client = build_client(self.inner.options.connect_timeout)?;
        Ok(self.inner.http.get_or_init(|| client).clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(path: &str, headers: &[(&str, &str)]) -> HttpCall {
        HttpCall {
            method: "POST".into(),
            path: path.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn rejects_urls_and_reserved_headers() {
        assert!(validate(&call("/mcp", &[("accept", "application/json")])).is_ok());
        for path in ["mcp", "//evil/mcp", "http://evil/mcp", "/x?u=https://e"] {
            assert!(validate(&call(path, &[])).is_err(), "{path}");
        }
        for name in [
            "Authorization",
            "x-cua-env-authorization",
            "x-cua-principal-bin",
            "host",
        ] {
            assert!(validate(&call("/mcp", &[(name, "x")])).is_err(), "{name}");
        }
    }

    #[test]
    fn requests_and_replies_never_show_their_secrets() {
        let headers = vec![("mcp-session-id".to_string(), "s3cret".to_string())];
        let call = HttpCall {
            body: b"s3cret".to_vec(),
            headers: headers.clone(),
            ..call("/mcp?key=s3cret", &[])
        };
        let reply = HttpReply {
            status: 200,
            headers,
            body: b"s3cret".to_vec(),
        };
        for shown in [format!("{call:?}"), format!("{reply:?}")] {
            assert!(shown.contains("mcp-session-id"), "{shown}");
            assert!(!shown.contains("s3cret"), "{shown}");
            // Bytes print as numbers.
            assert!(!shown.contains("115, 51"), "{shown}");
        }
    }

    #[test]
    fn keeps_duplicate_headers_in_order() {
        let (_, headers) = validate(&call("/mcp", &[("x-test", "a"), ("x-test", "b")])).unwrap();
        let values: Vec<_> = headers.iter().map(|(_, v)| v.to_str().unwrap()).collect();
        assert_eq!(values, ["a", "b"]);
    }
}
