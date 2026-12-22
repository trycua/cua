// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! OIDC authentication flows (PKCE `S256` loopback, RFC 8628 device flow,
//! `client_credentials`, and `refresh_token`) plus bearer credential resolution.

use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

use crate::config::{OIDC_CLIENT_ID, OIDC_SCOPES, oidc_issuer, validate_https_or_loopback_url};
use crate::credentials::{CredentialStore, StoredSession, now_unix_secs};
use crate::error::{CliError, Result};

/// Minimal subset of an OIDC discovery document.
#[derive(Debug, Clone, Deserialize)]
pub struct OidcDiscovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub device_authorization_endpoint: Option<String>,
}

impl OidcDiscovery {
    /// Validate that every endpoint URL uses `https://` or loopback `http://`.
    pub fn validate(&self) -> Result<()> {
        validate_https_or_loopback_url(&self.issuer, "OIDC discovery issuer")?;
        validate_https_or_loopback_url(
            &self.authorization_endpoint,
            "OIDC discovery authorization_endpoint",
        )?;
        validate_https_or_loopback_url(&self.token_endpoint, "OIDC discovery token_endpoint")?;
        if let Some(device_endpoint) = &self.device_authorization_endpoint {
            validate_https_or_loopback_url(
                device_endpoint,
                "OIDC discovery device_authorization_endpoint",
            )?;
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TokenErrorResponse {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeviceAuthResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    expires_in: u64,
    #[serde(default = "default_device_interval")]
    interval: u64,
}

fn default_device_interval() -> u64 {
    5
}

/// Decoded (unverified) JWT claims used strictly for local UX (`org` picking and `--status`).
#[derive(Debug, Clone, Default)]
pub struct JwtClaims {
    pub sub: Option<String>,
    pub exp: Option<u64>,
    pub preferred_username: Option<String>,
    pub organizations: Vec<String>,
}

/// Source that supplied the active bearer credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthSource {
    TokenEnv,
    ApiKeyEnv,
    ClientCredentialsEnv,
    StoredSession,
}

/// Resolved credential ready for an `Authorization: Bearer` header.
#[derive(Clone)]
pub struct ResolvedAuth {
    pub token: String,
    pub source: AuthSource,
}

impl std::fmt::Debug for ResolvedAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedAuth")
            .field("token", &"[REDACTED]")
            .field("source", &self.source)
            .finish()
    }
}

/// Generate a PKCE verifier and `S256` challenge (RFC 7636).
pub fn generate_pkce() -> (String, String) {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    let verifier = URL_SAFE_NO_PAD.encode(raw);
    let challenge = pkce_challenge(&verifier);
    (verifier, challenge)
}

/// Compute the `S256` PKCE code challenge for `verifier`.
pub fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Generate a cryptographically random URL-safe OAuth state value.
pub fn generate_state() -> String {
    let mut raw = [0u8; 24];
    rand::rng().fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

/// Decode the payload segment of a compact JWT for display and org selection.
/// Signature verification is performed server-side by the organization gateway.
pub fn decode_jwt_claims(token: &str) -> JwtClaims {
    let mut parts = token.split('.');
    let Some(_header) = parts.next() else {
        return JwtClaims::default();
    };
    let Some(payload) = parts.next() else {
        return JwtClaims::default();
    };
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(payload) else {
        return JwtClaims::default();
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return JwtClaims::default();
    };
    let mut orgs = Vec::new();
    if let Some(map) = val.get("organization").and_then(Value::as_object) {
        for key in map.keys() {
            orgs.push(key.clone());
        }
        orgs.sort();
    }
    JwtClaims {
        sub: val.get("sub").and_then(Value::as_str).map(str::to_string),
        exp: val.get("exp").and_then(Value::as_u64),
        preferred_username: val
            .get("preferred_username")
            .and_then(Value::as_str)
            .map(str::to_string),
        organizations: orgs,
    }
}

/// Build an HTTP client suitable for OIDC calls (no redirects, bounded timeout).
pub fn oidc_http_client() -> Result<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .user_agent(format!("cua/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| CliError::Transport(format!("failed to build HTTP client: {e}")))
}

/// Fetch OIDC discovery metadata for `issuer`.
pub async fn discover(http: &Client, issuer: &str) -> Result<OidcDiscovery> {
    let trimmed = issuer.trim();
    validate_https_or_loopback_url(trimmed, "OIDC issuer")?;
    let url = format!(
        "{}/.well-known/openid-configuration",
        trimmed.trim_end_matches('/')
    );
    let resp =
        http.get(&url).send().await.map_err(|e| {
            CliError::Transport(format!("failed to fetch OIDC discovery ({url}): {e}"))
        })?;
    if !resp.status().is_success() {
        return Err(CliError::Auth(format!(
            "OIDC discovery failed with HTTP {}",
            resp.status().as_u16()
        )));
    }
    let discovery = resp
        .json::<OidcDiscovery>()
        .await
        .map_err(|e| CliError::Auth(format!("invalid OIDC discovery payload: {e}")))?;
    discovery.validate()?;
    Ok(discovery)
}

/// Run the Authorization Code + PKCE (`S256`) loopback flow (RFC 8252).
pub async fn login_pkce(
    http: &Client,
    discovery: &OidcDiscovery,
    open_browser_flag: bool,
) -> Result<StoredSession> {
    discovery.validate()?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| CliError::General(format!("failed to bind loopback callback port: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| CliError::General(format!("failed to read loopback port: {e}")))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let (verifier, challenge) = generate_pkce();
    let state = generate_state();

    let mut auth_url = Url::parse(&discovery.authorization_endpoint)
        .map_err(|e| CliError::Auth(format!("invalid authorization endpoint URL: {e}")))?;
    auth_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", OIDC_CLIENT_ID)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", OIDC_SCOPES)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state);

    let auth_url_str = auth_url.to_string();
    if open_browser_flag {
        if let Err(err) = open_url_in_browser(&auth_url_str) {
            eprintln!("Open this URL in your browser to sign in ({err}):\n  {auth_url_str}");
        } else {
            eprintln!(
                "Opened browser to complete sign-in. If it did not open, visit:\n  {auth_url_str}"
            );
        }
    } else {
        eprintln!("Open this URL in your browser to sign in:\n  {auth_url_str}");
    }
    eprintln!("Waiting for authentication callback on 127.0.0.1:{port}...");

    let code = tokio::time::timeout(
        Duration::from_secs(300),
        wait_for_callback(&listener, &state),
    )
    .await
    .map_err(|_| CliError::Auth("timed out waiting for browser sign-in callback".to_string()))??;

    let mut form = BTreeMap::new();
    form.insert("grant_type", "authorization_code");
    form.insert("client_id", OIDC_CLIENT_ID);
    form.insert("code", code.as_str());
    form.insert("redirect_uri", redirect_uri.as_str());
    form.insert("code_verifier", verifier.as_str());

    let tok = exchange_token(http, &discovery.token_endpoint, &form).await?;
    Ok(session_from_token_response(
        tok,
        &discovery.issuer,
        None,
        None,
    ))
}

async fn wait_for_callback(listener: &TcpListener, expected_state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(e) => return Err(CliError::General(format!("callback accept error: {e}"))),
        };
        let mut buf = [0u8; 8192];
        let n = match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => continue,
            Ok(Ok(n)) => n,
        };
        let req = String::from_utf8_lossy(&buf[..n]);
        let first_line = req.lines().next().unwrap_or("");
        let target = first_line.split_whitespace().nth(1).unwrap_or("/");
        if !target.starts_with("/callback") {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            continue;
        }
        let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{target}")) else {
            let _ = write_callback_html(&mut stream, 400, "Invalid callback request.").await;
            continue;
        };
        let params: BTreeMap<String, String> = parsed.query_pairs().into_owned().collect();
        if let Some(err) = params.get("error") {
            let desc = params.get("error_description").cloned().unwrap_or_default();
            let _ = write_callback_html(
                &mut stream,
                400,
                "Sign-in failed. You can close this window and check your terminal.",
            )
            .await;
            return Err(CliError::Auth(if desc.is_empty() {
                format!("sign-in rejected: {err}")
            } else {
                format!("sign-in rejected: {err} ({desc})")
            }));
        }
        let state = params.get("state").map(String::as_str).unwrap_or("");
        if state != expected_state {
            let _ = write_callback_html(&mut stream, 400, "State mismatch. Please retry.").await;
            continue;
        }
        let Some(code) = params.get("code").filter(|c| !c.is_empty()) else {
            let _ = write_callback_html(&mut stream, 400, "Missing authorization code.").await;
            continue;
        };
        let _ = write_callback_html(
            &mut stream,
            200,
            "Signed in to Cua Cloud. You may close this browser tab.",
        )
        .await;
        return Ok(code.clone());
    }
}

async fn write_callback_html(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    message: &str,
) -> std::io::Result<()> {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let body = format!(
        "<!doctype html><html><body style=\"font-family:system-ui,sans-serif;padding:2rem\"><h2>Cua Cloud</h2><p>{message}</p></body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await
}

/// Run the OAuth 2.0 Device Authorization Grant (RFC 8628).
pub async fn login_device(http: &Client, discovery: &OidcDiscovery) -> Result<StoredSession> {
    discovery.validate()?;
    let endpoint = discovery
        .device_authorization_endpoint
        .as_deref()
        .ok_or_else(|| {
            CliError::Auth(
                "identity provider does not advertise a device authorization endpoint".to_string(),
            )
        })?;
    let mut init_form = BTreeMap::new();
    init_form.insert("client_id", OIDC_CLIENT_ID);
    init_form.insert("scope", OIDC_SCOPES);

    let resp = http
        .post(endpoint)
        .form(&init_form)
        .send()
        .await
        .map_err(|e| CliError::Transport(format!("device authorization request failed: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err(CliError::Auth(format!(
            "device authorization failed (HTTP {status}): {}",
            text.trim()
        )));
    }
    let device: DeviceAuthResponse = resp
        .json()
        .await
        .map_err(|e| CliError::Auth(format!("invalid device authorization response: {e}")))?;

    if let Some(complete) = &device.verification_uri_complete {
        eprintln!("To sign in, visit:\n  {complete}");
        eprintln!(
            "Or visit {} and enter code: {}",
            device.verification_uri, device.user_code
        );
    } else {
        eprintln!("To sign in, visit:\n  {}", device.verification_uri);
        eprintln!("Enter code: {}", device.user_code);
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(device.expires_in.max(10));
    let mut interval = Duration::from_secs(device.interval.max(1));

    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(CliError::Auth("device sign-in code expired".to_string()));
        }
        tokio::time::sleep(interval).await;

        let mut poll_form = BTreeMap::new();
        poll_form.insert("grant_type", "urn:ietf:params:oauth:grant-type:device_code");
        poll_form.insert("client_id", OIDC_CLIENT_ID);
        poll_form.insert("device_code", device.device_code.as_str());

        let resp = http
            .post(&discovery.token_endpoint)
            .form(&poll_form)
            .send()
            .await
            .map_err(|e| CliError::Transport(format!("device token poll failed: {e}")))?;
        if resp.status().is_success() {
            let tok: TokenResponse = resp
                .json()
                .await
                .map_err(|e| CliError::Auth(format!("invalid token response: {e}")))?;
            return Ok(session_from_token_response(
                tok,
                &discovery.issuer,
                None,
                None,
            ));
        }
        let body = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<TokenErrorResponse>(&body) {
            match err.error.as_str() {
                "authorization_pending" => continue,
                "slow_down" => {
                    interval += Duration::from_secs(5);
                    continue;
                }
                "expired_token" => {
                    return Err(CliError::Auth("device sign-in code expired".to_string()));
                }
                "access_denied" => {
                    return Err(CliError::Auth("sign-in was denied".to_string()));
                }
                code => {
                    return Err(CliError::Auth(format!(
                        "device sign-in failed: {code}{}",
                        err.error_description
                            .map(|d| format!(" ({d})"))
                            .unwrap_or_default()
                    )));
                }
            }
        }
        return Err(CliError::Auth(format!(
            "device sign-in failed: {}",
            body.trim()
        )));
    }
}

/// Refresh an interactive session using its `refresh_token`.
pub async fn refresh_session(http: &Client, session: &StoredSession) -> Result<StoredSession> {
    let refresh_token = session.refresh_token.as_deref().ok_or_else(|| {
        CliError::Auth("session expired and has no refresh token; run 'cua login'".to_string())
    })?;
    let issuer = session.issuer.as_deref().ok_or_else(|| {
        CliError::Auth("stored session is missing issuer; run 'cua login'".to_string())
    })?;
    let discovery = discover(http, issuer).await?;
    let mut form = BTreeMap::new();
    form.insert("grant_type", "refresh_token");
    form.insert("client_id", OIDC_CLIENT_ID);
    form.insert("refresh_token", refresh_token);
    let tok = exchange_token(http, &discovery.token_endpoint, &form).await?;
    let mut updated = session_from_token_response(tok, issuer, session.org.clone(), None);
    if updated.refresh_token.is_none() {
        updated.refresh_token = Some(refresh_token.to_string());
    }
    Ok(updated)
}

/// Exchange OAuth `client_credentials` for a short-lived Bearer JWT.
pub async fn exchange_client_credentials(
    http: &Client,
    issuer: &str,
    client_id: &str,
    client_secret: &str,
) -> Result<StoredSession> {
    let discovery = discover(http, issuer).await?;
    let mut form = BTreeMap::new();
    form.insert("grant_type", "client_credentials");
    form.insert("client_id", client_id);
    form.insert("client_secret", client_secret);
    form.insert("scope", "org-endpoint");
    let tok = exchange_token(http, &discovery.token_endpoint, &form).await?;
    Ok(session_from_token_response(
        tok,
        issuer,
        None,
        Some(client_id.to_string()),
    ))
}

async fn exchange_token(
    http: &Client,
    token_endpoint: &str,
    form: &BTreeMap<&str, &str>,
) -> Result<TokenResponse> {
    let resp = http
        .post(token_endpoint)
        .form(form)
        .send()
        .await
        .map_err(|e| CliError::Transport(format!("token request failed: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<TokenErrorResponse>(&body) {
            return Err(CliError::Auth(format!(
                "token exchange failed: {}{}",
                err.error,
                err.error_description
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default()
            )));
        }
        return Err(CliError::Auth(format!(
            "token exchange failed (HTTP {status}): {}",
            body.trim()
        )));
    }
    resp.json::<TokenResponse>()
        .await
        .map_err(|e| CliError::Auth(format!("invalid token response: {e}")))
}

fn session_from_token_response(
    tok: TokenResponse,
    issuer: &str,
    org: Option<String>,
    client_id: Option<String>,
) -> StoredSession {
    let claims = decode_jwt_claims(&tok.access_token);
    let expires_at = tok
        .expires_in
        .map(|s| now_unix_secs().saturating_add(s))
        .or(claims.exp);
    StoredSession {
        access_token: tok.access_token,
        refresh_token: tok.refresh_token,
        expires_at,
        org,
        issuer: Some(issuer.to_string()),
        subject: claims.sub,
        client_id,
    }
}

/// Environment variables participating in credential precedence.
#[derive(Clone, Default)]
pub struct AuthEnv {
    pub token: Option<String>,
    pub api_key: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
}

impl std::fmt::Debug for AuthEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthEnv")
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl AuthEnv {
    pub fn from_process() -> Self {
        let read = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Self {
            token: read("CUA_TOKEN"),
            api_key: read("CUA_API_KEY"),
            client_id: read("CUA_CLIENT_ID"),
            client_secret: read("CUA_CLIENT_SECRET"),
        }
    }
}

/// Resolve a bearer credential according to the contract precedence:
/// `CUA_TOKEN` > `CUA_API_KEY` > `CUA_CLIENT_ID` + `CUA_CLIENT_SECRET` > `cua login` session.
pub async fn resolve_bearer(
    env: &AuthEnv,
    store: &CredentialStore,
    force_refresh: bool,
) -> Result<ResolvedAuth> {
    if let Some(tok) = &env.token {
        return Ok(ResolvedAuth {
            token: tok.clone(),
            source: AuthSource::TokenEnv,
        });
    }
    if let Some(key) = &env.api_key {
        return Ok(ResolvedAuth {
            token: key.clone(),
            source: AuthSource::ApiKeyEnv,
        });
    }
    if let (Some(cid), Some(secret)) = (&env.client_id, &env.client_secret) {
        let issuer = oidc_issuer(store.is_staging())?;
        if !force_refresh && let Some(cached) = store.load_m2m(cid, &issuer) {
            return Ok(ResolvedAuth {
                token: cached.access_token,
                source: AuthSource::ClientCredentialsEnv,
            });
        }
        let http = oidc_http_client()?;
        let fresh = exchange_client_credentials(&http, &issuer, cid, secret).await?;
        store.save_m2m(&fresh);
        return Ok(ResolvedAuth {
            token: fresh.access_token,
            source: AuthSource::ClientCredentialsEnv,
        });
    }
    if let Some((session, _)) = store.load()? {
        if !force_refresh && !session.is_expired(30) {
            return Ok(ResolvedAuth {
                token: session.access_token,
                source: AuthSource::StoredSession,
            });
        }
        let http = oidc_http_client()?;
        let refreshed = refresh_session(&http, &session).await?;
        let _ = store.save(&refreshed);
        return Ok(ResolvedAuth {
            token: refreshed.access_token,
            source: AuthSource::StoredSession,
        });
    }
    Err(CliError::Auth(
        "not signed in; run 'cua login' or set CUA_API_KEY / CUA_TOKEN".to_string(),
    ))
}

/// Open an `https://` or loopback `http://` URL in the default browser.
pub fn open_url_in_browser(raw: &str) -> std::result::Result<(), String> {
    if raw.chars().any(char::is_control) {
        return Err("refusing to open URL containing control characters".to_string());
    }
    validate_https_or_loopback_url(raw, "browser").map_err(|e| e.to_string())?;

    #[cfg(target_os = "macos")]
    let status = Command::new("open").arg(raw).status();
    #[cfg(target_os = "linux")]
    let status = Command::new("xdg-open").arg(raw).status();
    #[cfg(target_os = "windows")]
    let status = Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", raw])
        .status();
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let status: std::io::Result<std::process::ExitStatus> =
        Err(std::io::Error::other("unsupported platform"));

    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("browser launcher exited with {s}")),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc7636_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_challenge(verifier), expected);

        let (v, c) = generate_pkce();
        assert_eq!(v.len(), 43);
        assert_eq!(pkce_challenge(&v), c);
    }

    #[test]
    fn decodes_jwt_organization_claim_map() {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"Bearer"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            br#"{"sub":"u-1","exp":1900000000,"preferred_username":"alice","organization":{"beta":{"id":"2"},"acme":{"id":"1"}}}"#,
        );
        let token = format!("{header}.{payload}.sig");
        let claims = decode_jwt_claims(&token);
        assert_eq!(claims.sub.as_deref(), Some("u-1"));
        assert_eq!(claims.exp, Some(1900000000));
        assert_eq!(claims.preferred_username.as_deref(), Some("alice"));
        assert_eq!(claims.organizations, vec!["acme", "beta"]);
    }

    #[tokio::test]
    async fn bearer_precedence_prefers_token_then_api_key_then_session() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CredentialStore::file_only(tmp.path().join(".cua"), false);
        store
            .save(&StoredSession {
                access_token: "session-jwt".into(),
                refresh_token: None,
                expires_at: Some(now_unix_secs() + 300),
                org: Some("acme".into()),
                issuer: None,
                subject: None,
                client_id: None,
            })
            .unwrap();

        let env_all = AuthEnv {
            token: Some("env-jwt".into()),
            api_key: Some("cua_k1_abc".into()),
            ..Default::default()
        };
        let r = resolve_bearer(&env_all, &store, false).await.unwrap();
        assert_eq!(r.source, AuthSource::TokenEnv);
        assert_eq!(r.token, "env-jwt");

        let env_key = AuthEnv {
            api_key: Some("cua_k1_abc".into()),
            ..Default::default()
        };
        let r = resolve_bearer(&env_key, &store, false).await.unwrap();
        assert_eq!(r.source, AuthSource::ApiKeyEnv);
        assert_eq!(r.token, "cua_k1_abc");

        let r = resolve_bearer(&AuthEnv::default(), &store, false)
            .await
            .unwrap();
        assert_eq!(r.source, AuthSource::StoredSession);
        assert_eq!(r.token, "session-jwt");
    }

    #[test]
    fn open_url_rejects_plaintext_remote() {
        assert!(open_url_in_browser("http://example.com").is_err());
        assert!(open_url_in_browser("http://example.com/a&calc").is_err());
        assert!(open_url_in_browser("file:///etc/passwd").is_err());
        assert!(open_url_in_browser("javascript:alert(1)").is_err());
        assert!(open_url_in_browser("https://example.com/\ncalc").is_err());
    }

    #[test]
    fn resolved_auth_and_auth_env_debug_redact_secrets() {
        let auth = ResolvedAuth {
            token: "secret-resolved-bearer".into(),
            source: AuthSource::TokenEnv,
        };
        let auth_dbg = format!("{auth:?}");
        assert!(!auth_dbg.contains("secret-resolved-bearer"));
        assert!(auth_dbg.contains("[REDACTED]"));
        assert!(auth_dbg.contains("TokenEnv"));

        let env = AuthEnv {
            token: Some("secret-env-token".into()),
            api_key: Some("secret-api-key".into()),
            client_id: Some("public-client-id".into()),
            client_secret: Some("secret-client-secret".into()),
        };
        let env_dbg = format!("{env:?}");
        assert!(!env_dbg.contains("secret-env-token"));
        assert!(!env_dbg.contains("secret-api-key"));
        assert!(!env_dbg.contains("secret-client-secret"));
        assert!(env_dbg.contains("[REDACTED]"));
        assert!(env_dbg.contains("public-client-id"));
    }

    #[tokio::test]
    async fn discover_rejects_plaintext_remote_issuer_and_endpoints() {
        let http = oidc_http_client().unwrap();
        assert!(discover(&http, "http://idp.example.com").await.is_err());

        let base_doc = |issuer: &str, auth: &str, token: &str, device: Option<&str>| {
            serde_json::json!({
                "issuer": issuer,
                "authorization_endpoint": auth,
                "token_endpoint": token,
                "device_authorization_endpoint": device,
            })
            .to_string()
        };

        let cases = [
            (
                "http://idp.example.com",
                "https://idp.example.com/auth",
                "https://idp.example.com/token",
                Some("https://idp.example.com/device"),
                false,
            ),
            (
                "https://idp.example.com",
                "http://idp.example.com/auth",
                "https://idp.example.com/token",
                Some("https://idp.example.com/device"),
                false,
            ),
            (
                "https://idp.example.com",
                "https://idp.example.com/auth",
                "http://idp.example.com/token",
                Some("https://idp.example.com/device"),
                false,
            ),
            (
                "https://idp.example.com",
                "https://idp.example.com/auth",
                "https://idp.example.com/token",
                Some("http://idp.example.com/device"),
                false,
            ),
            (
                "http://127.0.0.1:9000",
                "http://127.0.0.1:9000/auth",
                "http://127.0.0.1:9000/token",
                Some("http://127.0.0.1:9000/device"),
                true,
            ),
        ];

        for (issuer, auth, token, device, expect_ok) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let body = base_doc(issuer, auth, token, device);
            let server_body = body.clone();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{server_body}",
                    server_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });

            let res = discover(&http, &format!("http://{addr}")).await;
            server.await.unwrap();
            assert_eq!(res.is_ok(), expect_ok, "body={body}");
        }
    }

    #[tokio::test]
    async fn wait_for_callback_continues_past_empty_preconnect_and_wrong_path() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let waiter = tokio::spawn(async move { wait_for_callback(&listener, "expected-st").await });

        // Simulate a speculative browser preconnect that immediately disconnects.
        let preconnect = tokio::net::TcpStream::connect(addr).await.unwrap();
        drop(preconnect);

        // Simulate an unrelated request (/favicon.ico).
        let mut fav = tokio::net::TcpStream::connect(addr).await.unwrap();
        fav.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        drop(fav);

        // Send the real OAuth callback.
        let mut cb = tokio::net::TcpStream::connect(addr).await.unwrap();
        cb.write_all(
            b"GET /callback?code=auth-code-123&state=expected-st HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .await
        .unwrap();
        let mut resp = Vec::new();
        let _ = cb.read_to_end(&mut resp).await;

        let code = waiter.await.unwrap().unwrap();
        assert_eq!(code, "auth-code-123");
    }
}
