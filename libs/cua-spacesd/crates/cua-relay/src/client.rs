// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Machine side of the reverse tunnel (`cua-spacesd join`).
//!
//! Holds one outbound WebSocket to the relay, multiplexed with yamux. The
//! relay opens a yamux stream per client connection; each is spliced,
//! unchanged, into the local spacesd listener, so gRPC (h2), gRPC-Web,
//! WebSockets and `/files` work end to end. In account mode the relay never
//! sees the client's account token or device session (it strips both and
//! forwards a short-lived relay-signed assertion instead); it does still
//! parse every request in the clear to route and authorize it, the way any
//! TLS-terminating proxy does (see the crate README's "What the relay can
//! see"). Reconnects with exponential backoff (capped, with jitter) and
//! detects dead links with a heartbeat stream.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use futures_util::io::{AsyncReadExt as _, AsyncWriteExt as _};
use rand::Rng as _;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_util::compat::FuturesAsyncReadCompatExt as _;
use tokio_util::sync::CancellationToken;

use crate::assertion::{TrustedKeys, JWKS_HEADER, OWNER_HEADER};
use crate::{
    mux, ws::WsIo, CONNECT_PATH, HEARTBEAT_BYTE, MACHINE_ID_HEADER, PHONE_SUPPORT_HEADER,
    VERSION_HEADER,
};

/// What the relay told the machine about its account registration: the
/// keys that sign principal assertions and the owning account. Empty for
/// static-token relays.
#[derive(Debug, Default)]
pub struct AccountLink {
    /// Relay keys trusted for assertions.
    pub keys: TrustedKeys,
    /// Owning account, as the relay reported it.
    pub owner: RwLock<Option<String>>,
    /// Keys came from a pinned file: the handshake must present one of
    /// them, and only the pinned keys are trusted.
    pub pinned: std::sync::atomic::AtomicBool,
    /// Pinned Ed25519 keys (`x`).
    pinned_keys: RwLock<Vec<String>>,
}

impl AccountLink {
    /// Pins the relay keys from a JWKS file.
    pub fn pin_jwks_file(&self, path: &Path) -> Result<usize, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let n = self.keys.set_jwks_json(&raw)?;
        *self.pinned_keys.write().expect("pinned") = crate::assertion::ed25519_keys(&raw)?;
        self.pinned.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(n)
    }

    /// Pins the relay keys from JWKS JSON (the registration reply's
    /// `jwks`).
    pub fn pin_jwks_json(&self, raw: &str) -> Result<usize, String> {
        let n = self.keys.set_jwks_json(raw)?;
        *self.pinned_keys.write().expect("pinned") = crate::assertion::ed25519_keys(raw)?;
        self.pinned.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(n)
    }

    /// The owning account, if known.
    pub fn owner(&self) -> Option<String> {
        self.owner.read().expect("owner").clone()
    }
}

/// Join configuration.
#[derive(Debug, Clone)]
pub struct JoinConfig {
    /// Relay base URL (`wss://relay.example`, `https://…`, `ws://…`).
    pub relay_url: String,
    /// Machine-registration token for the relay (not the env token).
    pub relay_token: String,
    /// Persistent machine id.
    pub machine_id: String,
    /// spacesd version sent to the relay.
    pub version: String,
    /// Local spacesd listener every stream is spliced into.
    pub local: SocketAddr,
    /// Heartbeat interval.
    pub heartbeat: Duration,
    /// Backoff cap.
    pub max_backoff: Duration,
    /// After the relay answers 401 more than once with the same token, the
    /// first wait before the next try. The token is not valid any more (the
    /// computer was removed, or its token rotated), so retrying every few
    /// seconds only loads the relay; the wait doubles up to
    /// [`Self::max_reauth_backoff`] and ends early when the token changes.
    pub min_reauth_backoff: Duration,
    /// The longest wait between tries while the relay refuses the token.
    pub max_reauth_backoff: Duration,
    /// The first reconnect after a session that was up is spread over this
    /// long (uniformly from a tenth of it): a relay restart drops every
    /// machine at once, and they should not all knock together.
    pub reconnect_spread: Duration,
    /// Re-read the relay token from this file before every attempt (so
    /// `cua host setup` can rotate the machine token under a running
    /// service). Overrides `relay_token` when readable and non-empty.
    pub relay_token_file: Option<PathBuf>,
    /// Account registration details learned on the handshake.
    pub account: Arc<AccountLink>,
    /// Tell the relay this machine serves phones (it enforces the phone class on
    /// every call). A build that does not must say `false`: the relay then sends
    /// it nothing of a phone's.
    pub phone_support: bool,
    /// Notified before every attempt to dial the relay (the first one and
    /// each reconnect): the machine reads its pending deletions then (see
    /// [`pending_deletions`]).
    pub dialing: Option<Arc<tokio::sync::Notify>>,
}

impl JoinConfig {
    /// Defaults for everything but the relay, token, id and local address.
    pub fn new(
        relay_url: String,
        relay_token: String,
        machine_id: String,
        local: SocketAddr,
    ) -> Self {
        Self {
            relay_url,
            relay_token,
            machine_id,
            version: env!("CARGO_PKG_VERSION").into(),
            local,
            heartbeat: Duration::from_secs(15),
            max_backoff: Duration::from_secs(30),
            min_reauth_backoff: Duration::from_secs(60),
            max_reauth_backoff: Duration::from_secs(60 * 60),
            reconnect_spread: Duration::from_secs(5),
            relay_token_file: None,
            account: Arc::default(),
            phone_support: true,
            dialing: None,
        }
    }
}

/// Loads the machine id at `path`, creating a random one on first use. An id
/// that is there but cannot be read is an error, never a reason to replace it:
/// this computer would come back to the relay as another one.
pub fn load_or_create_machine_id(path: &Path) -> std::io::Result<String> {
    match std::fs::read(path) {
        Ok(existing) => {
            let id = String::from_utf8_lossy(&existing).trim().to_owned();
            if crate::valid_machine_id(&id) {
                return Ok(id);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::assertion::write_private(path, format!("{id}\n").as_bytes())?;
    Ok(id)
}

/// The WebSocket URL of the relay's connect endpoint.
pub fn connect_url(relay_url: &str) -> Result<String, String> {
    let mut url = url::Url::parse(relay_url).map_err(|_| "invalid relay URL".to_owned())?;
    let scheme = match url.scheme() {
        "wss" | "https" => "wss",
        "ws" | "http" => "ws",
        _ => return Err("unsupported relay scheme".into()),
    };
    url.set_scheme(scheme)
        .map_err(|_| "cannot set scheme".to_owned())?;
    let base = url.path().trim_end_matches('/').to_owned();
    url.set_path(&format!("{base}{CONNECT_PATH}"));
    Ok(url.to_string())
}

/// Backoff with jitter in [base/2, base], doubling up to `cap`.
pub fn backoff(attempt: u32, cap: Duration) -> Duration {
    backoff_with(attempt, cap, rand::thread_rng().gen_range(0.5..=1.0))
}

/// [`backoff`] with the jitter factor (0.5 to 1.0) given.
pub fn backoff_with(attempt: u32, cap: Duration, jitter: f64) -> Duration {
    let base = Duration::from_millis(500)
        .saturating_mul(1u32 << attempt.min(16))
        .min(cap);
    base.mul_f64(jitter)
}

/// How long to wait before the next connect. The first one after a session
/// that was up is spread over `spread` (`unit` is a random number from 0 to
/// 1): machines drop together when the relay restarts, and a thousand of
/// them retrying within half a second is a storm. Later attempts back off.
pub fn reconnect_delay(
    attempt: u32,
    cap: Duration,
    was_up: bool,
    spread: Duration,
    unit: f64,
) -> Duration {
    if was_up && attempt == 0 && !spread.is_zero() {
        let low = spread / 10;
        return low + (spread - low).mul_f64(unit.clamp(0.0, 1.0));
    }
    backoff_with(attempt, cap, 0.5 + 0.5 * unit.clamp(0.0, 1.0))
}

/// The wait after the `n`th 401 in a row with the same token (`n` from 1;
/// `unit` is a random number from 0 to 1). The first is an ordinary
/// reconnect backoff (a relay that is still loading, a token being rotated:
/// one more try); after that the wait starts at `min` and doubles to `max`,
/// with jitter so machines that lost their token together do not knock together.
pub fn reauth_delay(n: u32, cap: Duration, min: Duration, max: Duration, unit: f64) -> Duration {
    let unit = unit.clamp(0.0, 1.0);
    if n <= 1 {
        return backoff_with(0, cap, 0.5 + 0.5 * unit);
    }
    let base = min
        .saturating_mul(1u32 << (n - 2).min(16))
        .min(max.max(min));
    base.mul_f64(0.5 + 0.5 * unit)
}

/// The relay token to send now: the token file when readable and non-empty,
/// else the configured token.
fn current_token(config: &JoinConfig) -> String {
    config
        .relay_token_file
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| config.relay_token.clone())
}

/// How often a token file is re-read while waiting out 401s.
const TOKEN_POLL: Duration = Duration::from_secs(2);

/// Waits `delay`, or until the token changes (`cua host setup` rotated it)
/// when it comes from a file. Returns false on shutdown.
async fn wait_for_token_change(
    config: &JoinConfig,
    stale: &str,
    delay: Duration,
    shutdown: &CancellationToken,
) -> bool {
    let deadline = tokio::time::Instant::now() + delay;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let step = if config.relay_token_file.is_some() {
            left.min(TOKEN_POLL)
        } else {
            left
        };
        tokio::select! {
            _ = tokio::time::sleep(step) => {}
            _ = shutdown.cancelled() => return false,
        }
        if tokio::time::Instant::now() >= deadline || current_token(config) != stale {
            return true;
        }
    }
}

/// Why a session ended.
#[derive(Debug)]
pub enum SessionEnd {
    /// Shutdown requested.
    Shutdown,
    /// The relay refused the handshake (bad token, conflict, limit).
    Refused(String),
    /// The relay answered 401: it does not accept this computer's token
    /// (removed from the account, token rotated, account deleted). Retrying
    /// the same token cannot work.
    Unauthorized,
    /// Transport failure.
    Lost(String),
    /// The relay is busy admitting joins (`503` with `Retry-After`): come
    /// back after this long.
    Throttled(Duration),
}

/// Runs until `shutdown`: connect, serve, reconnect with backoff.
pub async fn run(config: JoinConfig, shutdown: CancellationToken) {
    let mut attempt = 0u32;
    // Consecutive 401s with the same token.
    let mut unauthorized = 0u32;
    let mut stale = String::new();
    loop {
        if let Some(dialing) = &config.dialing {
            dialing.notify_one();
        }
        let started = Instant::now();
        let token = current_token(&config);
        let end = session(&config, &shutdown).await;
        match &end {
            SessionEnd::Shutdown => return,
            SessionEnd::Unauthorized => {
                if token != stale {
                    stale = token.clone();
                    unauthorized = 0;
                }
                unauthorized = unauthorized.saturating_add(1);
                if unauthorized == 2 {
                    tracing::error!(
                        "the relay does not accept this computer's token: it was removed from \
                         the account or its token changed. Sign in again (`cua host setup`) to \
                         add it back. Retrying rarely until the token changes"
                    );
                } else {
                    tracing::warn!("relay join refused: HTTP 401");
                }
            }
            SessionEnd::Refused(reason) => tracing::warn!(%reason, "relay join refused"),
            SessionEnd::Lost(reason) => tracing::info!(%reason, "relay connection lost"),
            SessionEnd::Throttled(after) => tracing::info!(?after, "the relay is busy"),
        }
        // A session that stayed up for a while resets the backoff.
        if started.elapsed() > Duration::from_secs(60) {
            attempt = 0;
        }
        let was_up = started.elapsed() > Duration::from_secs(10);
        if !matches!(end, SessionEnd::Unauthorized) {
            unauthorized = 0;
        }
        let delay = match &end {
            SessionEnd::Unauthorized => {
                let d = reauth_delay(
                    unauthorized,
                    config.max_backoff,
                    config.min_reauth_backoff,
                    config.max_reauth_backoff,
                    rand::thread_rng().gen_range(0.0..=1.0),
                );
                tracing::info!(delay = ?d, "reconnecting to the relay");
                if !wait_for_token_change(&config, &token, d, &shutdown).await {
                    return;
                }
                continue;
            }
            // The relay said when: that, and up to a second more.
            SessionEnd::Throttled(after) => {
                *after + Duration::from_millis(rand::thread_rng().gen_range(0..1000))
            }
            _ => {
                let d = reconnect_delay(
                    attempt,
                    config.max_backoff,
                    was_up,
                    config.reconnect_spread,
                    rand::thread_rng().gen_range(0.0..=1.0),
                );
                attempt = attempt.saturating_add(1);
                d
            }
        };
        tracing::info!(?delay, "reconnecting to the relay");
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = shutdown.cancelled() => return,
        }
    }
}

/// One relay session.
pub async fn session(config: &JoinConfig, shutdown: &CancellationToken) -> SessionEnd {
    let url = match connect_url(&config.relay_url) {
        Ok(url) => url,
        Err(e) => return SessionEnd::Refused(e),
    };
    let mut request = match url.as_str().into_client_request() {
        Ok(r) => r,
        Err(_) => return SessionEnd::Refused("invalid relay WebSocket request".into()),
    };
    let headers = request.headers_mut();
    let header = |v: &str| http::HeaderValue::from_str(v).map_err(|e| e.to_string());
    let token = current_token(config);
    match (
        header(&format!("Bearer {token}")),
        header(&config.machine_id),
        header(&config.version),
    ) {
        (Ok(auth), Ok(id), Ok(version)) => {
            headers.insert(http::header::AUTHORIZATION, auth);
            headers.insert(MACHINE_ID_HEADER, id);
            headers.insert(VERSION_HEADER, version);
            // This build knows the phone class (the machine side enforces it).
            if config.phone_support {
                headers.insert(PHONE_SUPPORT_HEADER, http::HeaderValue::from_static("1"));
            }
        }
        _ => return SessionEnd::Refused("invalid header value".into()),
    }
    let connect = crate::transport::connect(request);
    let socket = tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(20), connect) => match r {
            Ok(Ok((socket, response))) => {
                if let Err(reason) = learn_account(&config.account, response.headers()) {
                    tracing::error!(%reason, "refusing the relay");
                    return SessionEnd::Refused(reason);
                }
                socket
            }
            Ok(Err(end)) => return end,
            Err(_) => return SessionEnd::Lost("connect timed out".into()),
        },
        _ = shutdown.cancelled() => return SessionEnd::Shutdown,
    };
    tracing::info!(machine = %config.machine_id, "joined relay");
    let (inbound_tx, mut inbound_rx) = mpsc::channel(256);
    let (handle, mut driver) = mux::spawn(
        WsIo::new(socket),
        yamux::Mode::Server,
        inbound_tx,
        mux::COMPUTER_MAX_STREAMS,
        mux::COMPUTER_WINDOW_BYTES,
    );
    let local = config.local;
    let accept = async move {
        while let Some(stream) = inbound_rx.recv().await {
            tokio::spawn(splice(stream, local));
        }
    };
    let heartbeat = heartbeat(handle.clone(), config.heartbeat);
    let end = tokio::select! {
        _ = shutdown.cancelled() => SessionEnd::Shutdown,
        result = &mut driver => SessionEnd::Lost(match result {
            Ok(Ok(())) => "relay closed the connection".into(),
            Ok(Err(e)) => e.to_string(),
            Err(e) => e.to_string(),
        }),
        _ = accept => SessionEnd::Lost("stream acceptor ended".into()),
        reason = heartbeat => SessionEnd::Lost(reason),
    };
    // The connection ends with the session: a stopped client must not leave
    // its relay connection up until the relay's heartbeat notices.
    driver.abort();
    end
}

/// The relay's HTTP base for its REST routes (`ws(s)://` becomes
/// `http(s)://`; no trailing slash).
pub fn http_base(relay_url: &str) -> Result<String, String> {
    let mut url = url::Url::parse(relay_url).map_err(|_| "invalid relay URL".to_owned())?;
    let scheme = match url.scheme() {
        "wss" | "https" => "https",
        "ws" | "http" => "http",
        _ => return Err("unsupported relay scheme".into()),
    };
    url.set_scheme(scheme)
        .map_err(|_| "cannot set scheme".to_owned())?;
    Ok(url.to_string().trim_end_matches('/').to_owned())
}

/// What went wrong asking the relay for this machine's pending deletions.
#[derive(Debug)]
pub enum PendingError {
    /// The relay does not know this token (nothing is pending for a
    /// removed computer, or the token is wrong): ask again much later.
    Unknown(String),
    /// Anything else (network, a relay error, an old relay without the
    /// route): ask again soon.
    Failed(String),
}

impl std::fmt::Display for PendingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PendingError::Unknown(m) | PendingError::Failed(m) => f.write_str(m),
        }
    }
}

fn pending_http() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_default()
}

async fn pending_error(r: reqwest::Response) -> PendingError {
    let status = r.status();
    let body = r.text().await.unwrap_or_default();
    let message = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_owned))
        .unwrap_or(body);
    let text = format!("relay answered {status}: {message}");
    if status == http::StatusCode::UNAUTHORIZED {
        PendingError::Unknown(text)
    } else {
        PendingError::Failed(text)
    }
}

/// The Spaces this machine's owner deleted while it was removed from the
/// account ([`crate::pending_deletions`]), read with its machine token.
pub async fn pending_deletions(
    relay_url: &str,
    machine_id: &str,
    token: &str,
) -> Result<Vec<crate::pending_deletions::PendingSpace>, PendingError> {
    #[derive(serde::Deserialize)]
    struct Answer {
        #[serde(default)]
        spaces: Vec<crate::pending_deletions::PendingSpace>,
    }
    let base = http_base(relay_url).map_err(PendingError::Failed)?;
    let r = pending_http()
        .get(format!("{base}/v1/machines/{machine_id}/pending-deletions"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| PendingError::Failed(e.to_string()))?;
    if !r.status().is_success() {
        return Err(pending_error(r).await);
    }
    r.json::<Answer>()
        .await
        .map(|a| a.spaces)
        .map_err(|e| PendingError::Failed(e.to_string()))
}

/// Tells the relay this machine deleted `space` (one of its pending
/// deletions). Idempotent.
pub async fn ack_pending_deletion(
    relay_url: &str,
    machine_id: &str,
    token: &str,
    space: &str,
) -> Result<(), PendingError> {
    let base = http_base(relay_url).map_err(PendingError::Failed)?;
    let r = pending_http()
        .post(format!(
            "{base}/v1/machines/{machine_id}/pending-deletions/{space}/ack"
        ))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| PendingError::Failed(e.to_string()))?;
    if !r.status().is_success() {
        return Err(pending_error(r).await);
    }
    Ok(())
}

/// Records the relay keys and owner from the 101 response. With pinned
/// keys, the relay must present one of them (else it is not the relay this
/// machine was set up with, and the session is refused).
pub fn learn_account(link: &AccountLink, headers: &http::HeaderMap) -> Result<(), String> {
    let owner = headers
        .get(OWNER_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let jwks = headers.get(JWKS_HEADER).and_then(|v| v.to_str().ok());
    if link.pinned.load(std::sync::atomic::Ordering::SeqCst) {
        let pinned = link.pinned_keys.read().expect("pinned").clone();
        let presented = match jwks {
            Some(value) => {
                crate::assertion::ed25519_keys(&crate::assertion::decode_jwks_header(value)?)?
            }
            None => {
                return Err("the relay presented no assertion key; this computer pins one".into())
            }
        };
        if !presented.iter().any(|k| pinned.contains(k)) {
            return Err(
                "the relay's assertion key does not match the pinned key (relay-jwks.json)".into(),
            );
        }
        *link.owner.write().expect("owner") = owner;
        return Ok(());
    }
    *link.owner.write().expect("owner") = owner.clone();
    if let Some(jwks) = jwks {
        match link.keys.set_from_header(jwks) {
            Ok(n) => {
                tracing::info!(keys = n, owner = ?owner.as_deref().map(crate::ident::tag), "account mode: trusting the relay's assertion keys")
            }
            Err(error) => tracing::warn!(%error, "ignoring the relay's key header"),
        }
    }
    Ok(())
}

async fn splice(stream: mux::MuxStream, local: SocketAddr) {
    let mut remote = stream.compat();
    match tokio::net::TcpStream::connect(local).await {
        Ok(mut tcp) => {
            let _ = tcp.set_nodelay(true);
            let _ = tokio::io::copy_bidirectional(&mut remote, &mut tcp).await;
        }
        Err(error) => tracing::warn!(%error, %local, "cannot reach the local spacesd"),
    }
}

/// Opens a stream every `interval`, writes one byte and expects it back.
/// Returns the failure reason.
async fn heartbeat(handle: mux::MuxHandle, interval: Duration) -> String {
    let mut misses = 0u32;
    loop {
        tokio::time::sleep(interval).await;
        let probe = async {
            let mut stream = handle.open().await.map_err(|e| e.to_string())?;
            stream
                .write_all(&[HEARTBEAT_BYTE])
                .await
                .map_err(|e| e.to_string())?;
            stream.flush().await.map_err(|e| e.to_string())?;
            let mut buf = [0u8; 1];
            stream
                .read_exact(&mut buf)
                .await
                .map_err(|e| e.to_string())?;
            let _ = stream.close().await;
            if buf[0] == HEARTBEAT_BYTE {
                Ok(())
            } else {
                Err("bad heartbeat reply".to_owned())
            }
        };
        // A busy tunnel (a multi-GiB transfer shares the one WebSocket) can
        // delay the echo; only a dead link fails twice in a row.
        match tokio::time::timeout(heartbeat_deadline(interval), probe).await {
            Ok(Ok(())) => misses = 0,
            Ok(Err(e)) => return format!("heartbeat failed: {e}"),
            Err(_) => {
                misses += 1;
                if misses >= 2 {
                    return "heartbeat timed out twice".into();
                }
                tracing::debug!("heartbeat slow; retrying");
            }
        }
    }
}

/// How long one heartbeat echo may take.
pub fn heartbeat_deadline(interval: Duration) -> Duration {
    (interval * 3).max(Duration::from_secs(20))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_urls() {
        assert_eq!(
            connect_url("https://relay.example").unwrap(),
            "wss://relay.example/relay/v1/connect"
        );
        assert_eq!(
            connect_url("ws://r:8080/base/").unwrap(),
            "ws://r:8080/base/relay/v1/connect"
        );
        assert!(connect_url("ftp://x").is_err());
    }

    #[test]
    fn repeated_401s_back_off_to_the_cap_and_never_below_the_floor() {
        let cap = Duration::from_secs(30);
        let (min, max) = (Duration::from_secs(60), Duration::from_secs(3600));
        // The first 401 is one ordinary retry.
        assert!(reauth_delay(1, cap, min, max, 1.0) <= cap);
        // Then at least half the floor, doubling, never past the cap.
        assert_eq!(reauth_delay(2, cap, min, max, 1.0), min);
        assert_eq!(reauth_delay(3, cap, min, max, 1.0), min * 2);
        assert!(reauth_delay(2, cap, min, max, 0.0) >= min / 2);
        for n in [10, 40, u32::MAX] {
            assert_eq!(reauth_delay(n, cap, min, max, 1.0), max);
            assert!(reauth_delay(n, cap, min, max, 0.0) >= max / 2);
        }
    }

    #[test]
    fn backoff_is_capped_and_jittered() {
        let cap = Duration::from_secs(30);
        for attempt in 0..40 {
            let d = backoff(attempt, cap);
            assert!(d <= cap);
            assert!(d >= Duration::from_millis(250));
        }
        assert!(backoff(20, cap) >= Duration::from_secs(15));
    }

    #[test]
    fn http_base_turns_the_relay_url_into_its_rest_base() {
        assert_eq!(
            http_base("wss://relay.cua.ai").unwrap(),
            "https://relay.cua.ai"
        );
        assert_eq!(
            http_base("ws://127.0.0.1:9/").unwrap(),
            "http://127.0.0.1:9"
        );
        assert_eq!(
            http_base("https://r.example/base/").unwrap(),
            "https://r.example/base"
        );
        assert!(http_base("ftp://x").is_err());
    }

    #[test]
    fn the_first_reconnect_after_a_session_is_spread_and_later_ones_back_off() {
        let cap = Duration::from_secs(30);
        let spread = Duration::from_secs(5);
        // A session that was up: anywhere from a tenth of the spread to all of it.
        assert_eq!(
            reconnect_delay(0, cap, true, spread, 0.0),
            Duration::from_millis(500)
        );
        assert_eq!(
            reconnect_delay(0, cap, true, spread, 1.0),
            Duration::from_secs(5)
        );
        assert_eq!(
            reconnect_delay(0, cap, true, spread, 0.5),
            Duration::from_millis(2750)
        );
        // One that never got up, or a second try: the doubling backoff, whatever the spread.
        assert_eq!(
            reconnect_delay(0, cap, false, spread, 1.0),
            Duration::from_millis(500)
        );
        assert_eq!(
            reconnect_delay(1, cap, true, spread, 1.0),
            Duration::from_secs(1)
        );
        assert!(reconnect_delay(20, cap, true, spread, 1.0) <= cap);
        // No spread configured: the old behaviour.
        assert_eq!(
            reconnect_delay(0, cap, true, Duration::ZERO, 1.0),
            Duration::from_millis(500)
        );
    }

    #[test]
    fn a_thousand_machines_dropped_together_do_not_retry_in_one_second() {
        // Evenly spaced "random" draws: how many of 1,000 retry in the busiest second.
        let cap = Duration::from_secs(30);
        let mut per_second = std::collections::BTreeMap::<u64, u32>::new();
        for i in 0..1000 {
            let d = reconnect_delay(0, cap, true, Duration::from_secs(5), f64::from(i) / 999.0);
            *per_second.entry(d.as_secs()).or_default() += 1;
        }
        let busiest = per_second.values().copied().max().unwrap();
        // Before: all 1,000 inside half a second. Now: about 220 a second.
        assert!(busiest <= 260, "{busiest} in one second: {per_second:?}");
    }

    #[test]
    fn pinned_key_must_match_the_handshake() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().unwrap();
        let pinned = crate::assertion::RelayKey::generate();
        let path = dir.path().join("relay-jwks.json");
        std::fs::write(&path, pinned.jwks().to_string()).unwrap();
        let link = AccountLink::default();
        link.pin_jwks_file(&path).unwrap();
        let header = |k: &crate::assertion::RelayKey| {
            let mut h = http::HeaderMap::new();
            h.insert(
                JWKS_HEADER,
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(k.jwks().to_string())
                    .parse()
                    .unwrap(),
            );
            h.insert(OWNER_HEADER, "ada".parse().unwrap());
            h
        };
        assert!(learn_account(&link, &header(&pinned)).is_ok());
        assert_eq!(link.owner().as_deref(), Some("ada"));
        let other = crate::assertion::RelayKey::generate();
        let err = learn_account(&link, &header(&other)).unwrap_err();
        assert!(err.contains("does not match"), "{err}");
        assert!(learn_account(&link, &http::HeaderMap::new()).is_err());
        // Unpinned: the handshake key is learned.
        let open = AccountLink::default();
        learn_account(&open, &header(&other)).unwrap();
        assert_eq!(open.keys.len(), 1);
    }

    #[test]
    fn machine_id_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spacesd/id");
        let first = load_or_create_machine_id(&path).unwrap();
        assert!(crate::valid_machine_id(&first));
        assert_eq!(load_or_create_machine_id(&path).unwrap(), first);
    }

    #[cfg(unix)]
    #[test]
    fn a_machine_id_that_cannot_be_read_is_kept() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("id");
        let first = load_or_create_machine_id(&path).unwrap();
        let mode = |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
        mode(0o000).unwrap();
        // Root reads it all the same.
        if std::fs::read(&path).is_err() {
            assert!(load_or_create_machine_id(&path).is_err());
        }
        mode(0o600).unwrap();
        assert_eq!(load_or_create_machine_id(&path).unwrap(), first);
    }
}
