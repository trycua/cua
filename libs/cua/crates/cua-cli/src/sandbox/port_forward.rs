// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua sb port-forward NAME PORT[:LOCAL]`.
//!
//! In daemon mode the forward's loopback listener (and any spacesd tunnel
//! passthrough) lives in the `cua` daemon, so stopping or restarting the daemon
//! invalidates it. This module owns the user-facing local TCP listener and
//! watches the daemon's HTTP/2 transport (plus upstream dial failures): when
//! the daemon goes away it immediately stops relaying to the stale upstream,
//! reports the disconnect on stderr, re-resolves the daemon address with
//! bounded exponential backoff, and transparently re-opens the forward on the
//! same local address once the daemon returns. Unrecoverable errors (such as a
//! deleted sandbox) and Ctrl-C/SIGTERM close the listener and exit cleanly.

use super::{print, sandbox_with_token, space_for};
use crate::util::internal;
use cua_daemon::client::{DaemonAddress, DaemonClient, DaemonWatch};
use cua_sdk::{Cua, CuaError, CuaMode, PortForward};
use std::{fmt, future::Future, io::Write, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{JoinHandle, JoinSet},
    time::Instant,
};

/// Initial delay before retrying a daemon reconnect.
const RECONNECT_BACKOFF_INITIAL: Duration = Duration::from_millis(200);
/// Maximum delay between daemon reconnect attempts.
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(5);
/// How long an idle watched daemon connection waits between HTTP/2 PINGs.
const WATCH_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// How long a watched daemon connection waits for an HTTP/2 PING reply.
const WATCH_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a daemon `GetInfo` probe may take before counting as unresponsive.
const WATCH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on closing a previous daemon forward so a dead daemon cannot stall
/// disconnect handling or Ctrl-C exit.
const CLOSE_FORWARD_TIMEOUT: Duration = Duration::from_secs(1);
/// Bound on connecting to the daemon's loopback forward listener.
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Brief pause after a transient `TcpListener::accept` error (e.g. `EMFILE`).
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// How to re-resolve the daemon after a disconnect or restart.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum DaemonSource {
    /// Default discovery (`~/.cua/daemon.json`, falling back to the default socket).
    Auto,
    /// Explicit `--daemon` / `CUA_DAEMON` (and optional `--daemon-token`).
    Explicit {
        address: String,
        token: Option<String>,
    },
    /// Spawn channel inside a Space (`CUA_SPAWN` / `spawn_dirs`).
    SpawnChannel,
}

impl std::fmt::Debug for DaemonSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => f.write_str("Auto"),
            Self::Explicit { address, token } => f
                .debug_struct("Explicit")
                .field("address", address)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::SpawnChannel => f.write_str("SpawnChannel"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ReconnectPolicy {
    initial: Duration,
    max: Duration,
    probe_timeout: Duration,
    keepalive_interval: Duration,
    keepalive_timeout: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial: RECONNECT_BACKOFF_INITIAL,
            max: RECONNECT_BACKOFF_MAX,
            probe_timeout: WATCH_PROBE_TIMEOUT,
            keepalive_interval: WATCH_KEEPALIVE_INTERVAL,
            keepalive_timeout: WATCH_KEEPALIVE_TIMEOUT,
        }
    }
}

/// Identifies a running daemon instance across restarts (including sequential
/// daemons sharing the same PID or Unix socket path).
#[derive(Clone, PartialEq, Eq)]
struct DaemonInstance {
    pid: u32,
    started_at: Option<(i64, i32)>,
    socket_path: String,
    loopback_url: String,
    loopback_token: String,
}

impl fmt::Debug for DaemonInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonInstance")
            .field("pid", &self.pid)
            .field("started_at", &self.started_at)
            .field("socket_path", &self.socket_path)
            .field("loopback_url", &self.loopback_url)
            .field(
                "loopback_token",
                if self.loopback_token.is_empty() {
                    &""
                } else {
                    &"<redacted>"
                },
            )
            .finish()
    }
}

impl DaemonInstance {
    fn from_info(info: &cua_proto::daemon::v1::GetInfoResponse) -> Option<Self> {
        // Scoped spawn-channel servers omit identity fields (all zero/empty).
        if info.pid == 0
            && info.started_at.is_none()
            && info.socket_path.is_empty()
            && info.loopback_url.is_empty()
            && info.loopback_token.is_empty()
        {
            return None;
        }
        Some(Self {
            pid: info.pid,
            started_at: info.started_at.as_ref().map(|t| (t.seconds, t.nanos)),
            socket_path: info.socket_path.clone(),
            loopback_url: info.loopback_url.clone(),
            loopback_token: info.loopback_token.clone(),
        })
    }
}

enum ConnectAttempt {
    Connected {
        address: DaemonAddress,
        watch: Box<DaemonWatch>,
    },
    Unavailable(CuaError),
    Fatal(CuaError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DisconnectKind {
    Daemon,
    Forward,
}

impl DaemonSource {
    async fn resolve(
        &self,
        allow_missing_discovery_token: bool,
    ) -> Result<(DaemonAddress, bool), ConnectAttempt> {
        match self {
            Self::Auto => {
                let addr = tokio::task::spawn_blocking(cua_daemon::client::live_address)
                    .await
                    .map_err(|e| ConnectAttempt::Fatal(internal(e)))?;
                match addr {
                    Some(a) => Ok((a, true)),
                    None => Err(ConnectAttempt::Unavailable(CuaError::DaemonNotRunning(
                        cua_daemon::DAEMON_NOT_RUNNING.into(),
                    ))),
                }
            }
            Self::SpawnChannel => {
                let addr = tokio::task::spawn_blocking(cua_daemon::client::spawn_channel)
                    .await
                    .map_err(|e| ConnectAttempt::Fatal(internal(e)))?;
                match addr {
                    Some(a) => Ok((a, false)),
                    None => Err(ConnectAttempt::Unavailable(CuaError::DaemonNotRunning(
                        cua_daemon::DAEMON_NOT_RUNNING.into(),
                    ))),
                }
            }
            Self::Explicit { address, token } => {
                let address_owned = address.clone();
                let token_owned = token.clone();
                let is_http = {
                    let trimmed = address.trim();
                    trimmed.starts_with("http://") || trimmed.starts_with("https://")
                };
                let resolved = tokio::task::spawn_blocking(move || {
                    DaemonAddress::resolve(Some(&address_owned), token_owned)
                })
                .await
                .map_err(|e| ConnectAttempt::Fatal(internal(e)))?;
                match resolved {
                    Ok(a) => Ok((a, false)),
                    Err(e @ cua_daemon::Error::InvalidArgument(_))
                        if allow_missing_discovery_token && token.is_none() && is_http =>
                    {
                        // Explicit loopback URL whose token came from daemon.json:
                        // while the daemon is stopped the discovery file is gone.
                        Err(ConnectAttempt::Unavailable(e.into()))
                    }
                    Err(e) => Err(ConnectAttempt::Fatal(e.into())),
                }
            }
        }
    }

    async fn connect_watched(
        &self,
        policy: &ReconnectPolicy,
        allow_missing_discovery_token: bool,
    ) -> ConnectAttempt {
        let (address, check_identity) = match self.resolve(allow_missing_discovery_token).await {
            Ok(v) => v,
            Err(attempt) => return attempt,
        };
        match DaemonClient::connect_watched_with(
            address.clone(),
            policy.keepalive_interval,
            policy.keepalive_timeout,
            policy.probe_timeout,
        )
        .await
        {
            Ok(watch) => {
                if check_identity && let Err(e) = cua_daemon::identity::check(&watch.info) {
                    // `identity::check` maps to `DaemonNotRunning`, so return
                    // it as fatal rather than looping on a mismatched daemon.
                    return ConnectAttempt::Fatal(e.into());
                }
                ConnectAttempt::Connected {
                    address,
                    watch: Box::new(watch),
                }
            }
            Err(e) => {
                let err: CuaError = e.into();
                if is_retryable_daemon_error(&err) {
                    return ConnectAttempt::Unavailable(err);
                }
                // A daemon restart can rotate the discovery/spawn token between
                // `resolve` and `GetInfo`. Retry only if the advertised address
                // or token already moved on.
                if matches!(err, CuaError::Unauthenticated(_))
                    && matches!(self, Self::Auto | Self::SpawnChannel)
                {
                    let changed = match self.resolve(true).await {
                        Ok((next, _)) => next != address,
                        Err(ConnectAttempt::Unavailable(_)) => true,
                        Err(ConnectAttempt::Fatal(_)) | Err(ConnectAttempt::Connected { .. }) => {
                            false
                        }
                    };
                    if changed {
                        return ConnectAttempt::Unavailable(err);
                    }
                }
                ConnectAttempt::Fatal(err)
            }
        }
    }
}

/// Runs `sb port-forward NAME PORT[:LOCAL]`.
pub(crate) async fn run(
    cua: &Arc<Cua>,
    source: Option<DaemonSource>,
    name: &str,
    spec: &str,
    no_wait: bool,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    run_with(
        cua,
        source,
        name,
        spec,
        no_wait,
        json,
        out,
        &mut std::io::stderr(),
        ReconnectPolicy::default(),
        crate::ci_cmd::shutdown_signal(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_with<F: Future<Output = ()>>(
    cua: &Arc<Cua>,
    source: Option<DaemonSource>,
    name: &str,
    spec: &str,
    no_wait: bool,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
    policy: ReconnectPolicy,
    shutdown: F,
) -> Result<i32, CuaError> {
    let (port, local) = parse_spec(spec)?;
    if no_wait || cua.mode() != CuaMode::Daemon {
        return run_embedded_or_once(cua, name, port, local, no_wait, json, out, err, shutdown)
            .await;
    }

    let source = source.unwrap_or(DaemonSource::Auto);
    let (address, watch) = match source.connect_watched(&policy, false).await {
        ConnectAttempt::Connected { address, watch } => (address, *watch),
        ConnectAttempt::Unavailable(e) | ConnectAttempt::Fatal(e) => return Err(e),
    };
    let active_cua = connect_cua(&address)?;
    let fwd = open_forward(&active_cua, name, port).await?;
    let target = fwd.local_addr();
    // Always own a stable loopback listener in daemon mode (even without
    // `:LOCAL`) so the printed address stays valid when the daemon restarts
    // and allocates a fresh ephemeral forward port.
    let (proxy, listen, out_url) = match &target {
        Some(t) => match LocalProxy::bind(local.unwrap_or(0), t.clone()).await {
            Ok(proxy) => {
                let bound = proxy.local_addr.clone();
                let url = rewritten_url(fwd.url(), t, &bound);
                (Some(proxy), Some(bound), url)
            }
            Err(e) => {
                let _ = tokio::time::timeout(CLOSE_FORWARD_TIMEOUT, fwd.close()).await;
                return Err(e);
            }
        },
        None => (None, None, fwd.url()),
    };

    emit_ready(out, name, port, listen.as_deref(), out_url.as_deref(), json);
    let _ = writeln!(err, "Press Ctrl-C to stop.");
    let _ = err.flush();

    let state = Supervise {
        source,
        name,
        port,
        policy,
        fwd: Some(fwd),
        watch: Some(watch),
        last_instance: None,
        generation: 0,
        proxy,
        connected_at: Instant::now(),
        backoff: policy.initial,
        disconnected: None,
        pending_daemon: None,
    };
    state.run(err, shutdown).await
}

#[allow(clippy::too_many_arguments)]
async fn run_embedded_or_once<F: Future<Output = ()>>(
    cua: &Arc<Cua>,
    name: &str,
    port: u16,
    local: Option<u16>,
    no_wait: bool,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
    shutdown: F,
) -> Result<i32, CuaError> {
    let fwd = open_forward(cua, name, port).await?;
    let target = fwd.local_addr();
    let (proxy, listen, out_url) = match (local, &target) {
        (Some(l), Some(t)) => match bind_loopback(l).await {
            Ok((listener, bound)) => {
                let url = rewritten_url(fwd.url(), t, &bound);
                if no_wait {
                    drop(listener);
                    (None, Some(bound), url)
                } else {
                    (
                        Some(LocalProxy::from_listener(
                            listener,
                            bound.clone(),
                            t.clone(),
                        )),
                        Some(bound),
                        url,
                    )
                }
            }
            Err(e) => {
                let _ = fwd.close().await;
                return Err(e);
            }
        },
        _ => (None, target.clone(), fwd.url()),
    };
    emit_ready(out, name, port, listen.as_deref(), out_url.as_deref(), json);
    if !no_wait {
        let _ = writeln!(err, "Press Ctrl-C to stop.");
        let _ = err.flush();
        shutdown.await;
    }
    if let Some(proxy) = proxy {
        proxy.close().await;
    }
    let _ = fwd.close().await;
    Ok(0)
}

fn emit_ready(
    out: &mut dyn Write,
    name: &str,
    port: u16,
    listen: Option<&str>,
    url: Option<&str>,
    json: bool,
) {
    let addr = listen.or(url).unwrap_or_default();
    print(
        out,
        serde_json::json!({"name": name, "guest_port": port, "local_addr": listen, "url": url}),
        json,
        || format!("Forwarding {addr} -> {name}:{port}"),
    );
    let _ = out.flush();
}

struct Supervise<'a> {
    source: DaemonSource,
    name: &'a str,
    port: u16,
    policy: ReconnectPolicy,
    fwd: Option<Arc<PortForward>>,
    watch: Option<DaemonWatch>,
    last_instance: Option<DaemonInstance>,
    generation: u64,
    proxy: Option<LocalProxy>,
    connected_at: Instant,
    backoff: Duration,
    disconnected: Option<DisconnectKind>,
    pending_daemon: Option<(DaemonAddress, DaemonWatch)>,
}

impl Supervise<'_> {
    async fn run<F: Future<Output = ()>>(
        mut self,
        err: &mut dyn Write,
        shutdown: F,
    ) -> Result<i32, CuaError> {
        self.last_instance = self
            .watch
            .as_ref()
            .and_then(|w| DaemonInstance::from_info(&w.info));
        let mut shutdown = std::pin::pin!(shutdown);

        let result = loop {
            if self.watch.is_some() {
                let upstream_failed = tokio::select! {
                    biased;
                    () = &mut shutdown => break Ok(0),
                    () = async {
                        self.watch.as_mut().expect("checked Some").closed().await;
                    } => false,
                    () = wait_probe_failed(&mut self.proxy, self.generation) => true,
                };

                let was_healthy = self.connected_at.elapsed() >= self.policy.max;
                if was_healthy {
                    self.backoff = self.policy.initial;
                }

                let probe = tokio::select! {
                    biased;
                    () = &mut shutdown => break Ok(0),
                    r = self.source.connect_watched(&self.policy, true) => r,
                };
                match probe {
                    ConnectAttempt::Connected { address, watch } => {
                        let next_instance = DaemonInstance::from_info(&watch.info);
                        let same_daemon =
                            self.last_instance.is_some() && next_instance == self.last_instance;
                        if !upstream_failed && same_daemon {
                            // The daemon itself stayed up and only closed the idle
                            // HTTP/2 connection; keep the active forward intact and
                            // back off if drops repeat rapidly.
                            self.watch = Some(*watch);
                            if !was_healthy {
                                let delay = self.backoff;
                                self.backoff = next_backoff(self.backoff, self.policy.max);
                                tokio::select! {
                                    biased;
                                    () = &mut shutdown => break Ok(0),
                                    () = wait_probe_failed(&mut self.proxy, self.generation) => {}
                                    () = tokio::time::sleep(delay) => {}
                                }
                            }
                            self.connected_at = Instant::now();
                            continue;
                        }
                        let kind = if same_daemon {
                            DisconnectKind::Forward
                        } else {
                            DisconnectKind::Daemon
                        };
                        if self.mark_disconnected(kind, err, &mut shutdown).await {
                            break Ok(0);
                        }
                        if same_daemon && !was_healthy {
                            let delay = self.backoff;
                            self.backoff = next_backoff(self.backoff, self.policy.max);
                            tokio::select! {
                                biased;
                                () = &mut shutdown => break Ok(0),
                                () = tokio::time::sleep(delay) => {}
                            }
                        }
                        self.pending_daemon = Some((address, *watch));
                    }
                    ConnectAttempt::Unavailable(_) => {
                        if self
                            .mark_disconnected(DisconnectKind::Daemon, err, &mut shutdown)
                            .await
                        {
                            break Ok(0);
                        }
                    }
                    ConnectAttempt::Fatal(e) => break Err(e),
                }
            }

            let (address, new_watch) = match self.pending_daemon.take() {
                Some(pair) => pair,
                None => {
                    let delay = self.backoff;
                    self.backoff = next_backoff(self.backoff, self.policy.max);
                    tokio::select! {
                        biased;
                        () = &mut shutdown => break Ok(0),
                        () = tokio::time::sleep(delay) => {}
                    }
                    match tokio::select! {
                        biased;
                        () = &mut shutdown => break Ok(0),
                        r = self.source.connect_watched(&self.policy, true) => r,
                    } {
                        ConnectAttempt::Connected { address, watch } => (address, *watch),
                        ConnectAttempt::Unavailable(_) => continue,
                        ConnectAttempt::Fatal(e) => break Err(e),
                    }
                }
            };

            let new_cua = match connect_cua(&address) {
                Ok(c) => c,
                Err(e) => break Err(e),
            };
            let new_fwd = match tokio::select! {
                biased;
                () = &mut shutdown => break Ok(0),
                r = open_forward(&new_cua, self.name, self.port) => r,
            } {
                Ok(f) => f,
                Err(e) if is_retryable_daemon_error(&e) => continue,
                Err(e) => break Err(e),
            };

            let shown = if let Some(proxy) = &self.proxy {
                let Some(new_target) = new_fwd.local_addr() else {
                    let _ = tokio::time::timeout(CLOSE_FORWARD_TIMEOUT, new_fwd.close()).await;
                    break Err(CuaError::Internal(
                        "reconnected port forward has no local address".into(),
                    ));
                };
                self.generation = self.generation.wrapping_add(1);
                proxy.set_upstream(new_target, self.generation);
                proxy.local_addr.clone()
            } else {
                new_fwd
                    .local_addr()
                    .or_else(|| new_fwd.url())
                    .unwrap_or_default()
            };

            let new_instance = DaemonInstance::from_info(&new_watch.info);
            let kind = self.disconnected.take().unwrap_or(DisconnectKind::Daemon);
            match kind {
                DisconnectKind::Daemon => {
                    let _ = writeln!(
                        err,
                        "Reconnected to the cua daemon; forwarding {shown} -> {}:{}",
                        self.name, self.port
                    );
                }
                DisconnectKind::Forward => {
                    let _ = writeln!(
                        err,
                        "Reconnected; forwarding {shown} -> {}:{}",
                        self.name, self.port
                    );
                }
            }
            let _ = err.flush();

            if self.last_instance.is_some() && new_instance != self.last_instance {
                self.backoff = self.policy.initial;
            }
            self.last_instance = new_instance;
            self.watch = Some(new_watch);
            self.fwd = Some(new_fwd);
            self.connected_at = Instant::now();
        };

        if let Some(proxy) = self.proxy.take() {
            proxy.close().await;
        }
        if let Some(fwd) = self.fwd.take() {
            let _ = tokio::time::timeout(CLOSE_FORWARD_TIMEOUT, fwd.close()).await;
        }
        result
    }

    /// Clears the active upstream, closes the previous forward (bounded), and
    /// prints a single disconnect notice per outage. Returns `true` if shutdown
    /// fired while closing the previous forward.
    async fn mark_disconnected<F: Future<Output = ()>>(
        &mut self,
        kind: DisconnectKind,
        err: &mut dyn Write,
        shutdown: &mut std::pin::Pin<&mut F>,
    ) -> bool {
        if let Some(proxy) = &self.proxy {
            proxy.clear_upstream();
        }
        self.watch = None;
        if self.disconnected.is_none() {
            match kind {
                DisconnectKind::Daemon => {
                    let _ = writeln!(
                        err,
                        "Lost connection to the cua daemon; waiting to reconnect..."
                    );
                }
                DisconnectKind::Forward => {
                    let _ = writeln!(
                        err,
                        "Forward to {}:{} lost; reconnecting...",
                        self.name, self.port
                    );
                }
            }
            let _ = err.flush();
            self.disconnected = Some(kind);
        }
        if let Some(old) = self.fwd.take() {
            tokio::select! {
                biased;
                () = shutdown.as_mut() => return true,
                _ = tokio::time::timeout(CLOSE_FORWARD_TIMEOUT, old.close()) => {}
            }
        }
        false
    }
}

async fn wait_probe_failed(proxy: &mut Option<LocalProxy>, generation: u64) {
    match proxy {
        Some(p) => p.probe_failed(generation).await,
        None => std::future::pending().await,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Upstream {
    addr: String,
    generation: u64,
}

/// Loopback TCP listener owned by the CLI that relays connections to a
/// dynamically updated upstream address and cleans up all tasks on drop/close.
struct LocalProxy {
    local_addr: String,
    upstream_tx: watch::Sender<Option<Upstream>>,
    failed_rx: watch::Receiver<Option<u64>>,
    task: Option<JoinHandle<()>>,
}

impl LocalProxy {
    async fn bind(bind_port: u16, initial_addr: String) -> Result<Self, CuaError> {
        let (listener, local_addr) = bind_loopback(bind_port).await?;
        Ok(Self::from_listener(listener, local_addr, initial_addr))
    }

    fn from_listener(listener: TcpListener, local_addr: String, initial_addr: String) -> Self {
        let (upstream_tx, mut upstream_rx) = watch::channel(Some(Upstream {
            addr: initial_addr,
            generation: 0,
        }));
        let (failed_tx, failed_rx) = watch::channel(None::<u64>);
        let task = tokio::spawn(async move {
            let mut active_gen = Some(0u64);
            let mut conns = JoinSet::new();
            loop {
                tokio::select! {
                    changed = upstream_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        sync_generation(&mut upstream_rx, &mut active_gen, &mut conns);
                    }
                    accepted = listener.accept() => {
                        sync_generation(&mut upstream_rx, &mut active_gen, &mut conns);
                        match accepted {
                            Ok((mut inbound, _)) => {
                                let Some(upstream) = upstream_rx.borrow().clone() else {
                                    // Disconnected and reconnecting: close immediately
                                    // rather than hanging or dialing a stale port.
                                    drop(inbound);
                                    continue;
                                };
                                let failed_tx = failed_tx.clone();
                                conns.spawn(async move {
                                    let _ = inbound.set_nodelay(true);
                                    let connected = tokio::time::timeout(
                                        UPSTREAM_CONNECT_TIMEOUT,
                                        TcpStream::connect(&upstream.addr),
                                    )
                                    .await;
                                    match connected {
                                        Ok(Ok(mut up)) => {
                                            let _ = up.set_nodelay(true);
                                            let _ = tokio::io::copy_bidirectional(
                                                &mut inbound,
                                                &mut up,
                                            )
                                            .await;
                                        }
                                        Ok(Err(e)) if is_dead_upstream_io(&e) => {
                                            report_failed_generation(&failed_tx, upstream.generation);
                                        }
                                        Ok(Err(_)) => {}
                                        Err(_) => {
                                            report_failed_generation(&failed_tx, upstream.generation);
                                        }
                                    }
                                });
                            }
                            Err(_) => {
                                tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                            }
                        }
                    }
                    Some(_) = conns.join_next(), if !conns.is_empty() => {}
                }
            }
        });
        Self {
            local_addr,
            upstream_tx,
            failed_rx,
            task: Some(task),
        }
    }

    fn set_upstream(&self, addr: String, generation: u64) {
        let _ = self.upstream_tx.send(Some(Upstream { addr, generation }));
    }

    fn clear_upstream(&self) {
        let _ = self.upstream_tx.send(None);
    }

    /// Resolves once an upstream dial fails for `generation`. Cancellation-safe.
    async fn probe_failed(&mut self, generation: u64) {
        loop {
            if *self.failed_rx.borrow_and_update() == Some(generation) {
                return;
            }
            if self.failed_rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    async fn close(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for LocalProxy {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn sync_generation(
    upstream_rx: &mut watch::Receiver<Option<Upstream>>,
    active_gen: &mut Option<u64>,
    conns: &mut JoinSet<()>,
) {
    let next_gen = upstream_rx
        .borrow_and_update()
        .as_ref()
        .map(|u| u.generation);
    if next_gen != *active_gen {
        conns.abort_all();
        while conns.try_join_next().is_some() {}
        *active_gen = next_gen;
    }
}

fn report_failed_generation(tx: &watch::Sender<Option<u64>>, generation: u64) {
    tx.send_if_modified(|slot| {
        if *slot != Some(generation) {
            *slot = Some(generation);
            true
        } else {
            false
        }
    });
}

fn is_dead_upstream_io(e: &std::io::Error) -> bool {
    use std::io::ErrorKind as K;
    matches!(
        e.kind(),
        K::ConnectionRefused | K::AddrNotAvailable | K::ConnectionReset | K::ConnectionAborted
    )
}

async fn bind_loopback(port: u16) -> Result<(TcpListener, String), CuaError> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| CuaError::InvalidArgument(format!("127.0.0.1:{port}: {e}")))?;
    let bound = listener.local_addr().map_err(internal)?.to_string();
    Ok((listener, bound))
}

fn parse_spec(spec: &str) -> Result<(u16, Option<u16>), CuaError> {
    let (port, local) = match spec.split_once(':') {
        Some((p, l)) => (p, Some(l)),
        None => (spec, None),
    };
    let bad = || CuaError::InvalidArgument(format!("bad port spec {spec:?} (PORT or PORT:LOCAL)"));
    let port: u16 = port.parse().map_err(|_| bad())?;
    let local: Option<u16> = local.map(|l| l.parse().map_err(|_| bad())).transpose()?;
    Ok((port, local))
}

fn rewritten_url(raw_url: Option<String>, target: &str, listen: &str) -> Option<String> {
    if raw_url.as_deref() == Some(format!("http://{target}").as_str()) {
        Some(format!("http://{listen}"))
    } else {
        raw_url
    }
}

fn next_backoff(current: Duration, max: Duration) -> Duration {
    current.saturating_mul(2).min(max)
}

fn is_retryable_daemon_error(e: &CuaError) -> bool {
    matches!(
        e,
        CuaError::DaemonNotRunning(_)
            | CuaError::Transport(_)
            | CuaError::Timeout(_)
            | CuaError::Closed(_)
    )
}

fn connect_cua(address: &DaemonAddress) -> Result<Arc<Cua>, CuaError> {
    match address {
        DaemonAddress::Url { url, token } => Cua::connect(Some(url.clone()), Some(token.clone())),
        DaemonAddress::Socket(path) => match path.to_str() {
            Some(s) => Cua::connect(Some(format!("unix:{s}")), None),
            None => Cua::connect(None, None),
        },
    }
}

async fn open_forward(cua: &Arc<Cua>, name: &str, port: u16) -> Result<Arc<PortForward>, CuaError> {
    let space = space_for(cua, name).await?;
    let sb = match &space {
        Some(_) => None,
        None => Some(sandbox_with_token(cua, name).await?),
    };
    // Every provider gets a loopback forward: local runtimes through the
    // published port (an unpublished one over the spacesd's /tunnel) and
    // url: sandboxes over the spacesd's /tunnel WebSocket; a Space on a pool
    // host through the Spaces API.
    match (&space, &sb) {
        (Some(space), _) => space.forward(port, None).await,
        (None, Some(sb)) => sb.forward(port).await,
        (None, None) => unreachable!("one of the two is set"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn a_daemon_source_does_not_print_its_token() {
        let shown = format!(
            "{:?}",
            DaemonSource::Explicit {
                address: "http://127.0.0.1:1".into(),
                token: Some("hunter2".into()),
            }
        );
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("127.0.0.1:1"), "{shown}");
    }

    async fn reply_server(reply: &'static [u8]) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = s.write_all(reply).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        (addr, task)
    }

    /// Greets every connection, then keeps it open until the peer closes it.
    async fn holding_server(greeting: &'static [u8]) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = s.write_all(greeting).await;
                    let _ = s.read(&mut [0u8; 1]).await;
                });
            }
        });
        (addr, task)
    }

    async fn read_all(addr: &str) -> Vec<u8> {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut buf))
            .await
            .expect("read timed out")
            .unwrap();
        buf
    }

    #[test]
    fn parse_spec_and_helpers() {
        assert_eq!(parse_spec("8080").unwrap(), (8080, None));
        assert_eq!(parse_spec("5432:15432").unwrap(), (5432, Some(15432)));
        assert!(parse_spec("abc").is_err());
        assert!(parse_spec("8080:nope").is_err());
        assert!(parse_spec("8080:99999").is_err());

        assert_eq!(
            rewritten_url(
                Some("http://127.0.0.1:5000".into()),
                "127.0.0.1:5000",
                "127.0.0.1:9000"
            ),
            Some("http://127.0.0.1:9000".into())
        );
        assert_eq!(
            rewritten_url(
                Some("https://example.invalid".into()),
                "127.0.0.1:5000",
                "127.0.0.1:9000"
            ),
            Some("https://example.invalid".into())
        );

        let max = Duration::from_secs(5);
        assert_eq!(
            next_backoff(Duration::from_millis(200), max),
            Duration::from_millis(400)
        );
        assert_eq!(next_backoff(Duration::from_secs(4), max), max);
    }

    #[test]
    fn daemon_instance_redacts_token_and_ignores_empty_info() {
        let empty = cua_proto::daemon::v1::GetInfoResponse::default();
        assert_eq!(DaemonInstance::from_info(&empty), None);

        let info = cua_proto::daemon::v1::GetInfoResponse {
            pid: 42,
            loopback_token: "secret-token-value".into(),
            ..Default::default()
        };
        let inst = DaemonInstance::from_info(&info).unwrap();
        let dbg = format!("{inst:?}");
        assert!(!dbg.contains("secret-token-value"), "{dbg}");
        assert!(dbg.contains("<redacted>"), "{dbg}");
    }

    #[tokio::test]
    async fn local_proxy_switches_upstream_and_closes_stale_connections() {
        let (addr_a, task_a) = reply_server(b"from-a").await;
        let (addr_b, task_b) = reply_server(b"from-b").await;
        let proxy = LocalProxy::bind(0, addr_a).await.unwrap();
        let listen = proxy.local_addr.clone();

        assert_eq!(read_all(&listen).await, b"from-a");

        // Hold a connection that is known to be relayed, so we can verify
        // `clear_upstream` drops it promptly.
        let (held_addr, task_held) = holding_server(b"ready").await;
        proxy.set_upstream(held_addr, 1);
        let mut held = TcpStream::connect(&listen).await.unwrap();
        let mut buf = [0u8; 8];
        held.read_exact(&mut buf[..5]).await.unwrap();
        assert_eq!(&buf[..5], b"ready");

        proxy.clear_upstream();
        let closed = tokio::time::timeout(Duration::from_secs(2), held.read(&mut buf))
            .await
            .expect("held connection stayed open after clear_upstream");
        assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");

        // New connections while disconnected close immediately with no bytes.
        let mut while_down = TcpStream::connect(&listen).await.unwrap();
        let down_read = tokio::time::timeout(Duration::from_secs(2), while_down.read(&mut buf))
            .await
            .expect("connection hung while disconnected");
        assert!(matches!(down_read, Ok(0) | Err(_)), "{down_read:?}");

        proxy.set_upstream(addr_b, 2);
        assert_eq!(read_all(&listen).await, b"from-b");

        let (addr_open, task_open) = holding_server(b"ready").await;
        proxy.set_upstream(addr_open, 3);
        // `close` returns only once the accept task, the sole owner of the
        // listener, is gone, and it takes the relayed connections with it.
        // Binding the port again would not show that: any other process or
        // test may take the free port, and a child being spawned by another
        // thread holds a copy of the listener until it execs.
        let mut relayed = TcpStream::connect(&listen).await.unwrap();
        relayed.read_exact(&mut buf[..5]).await.unwrap();
        assert_eq!(&buf[..5], b"ready");
        let accept_task = proxy.task.as_ref().unwrap().abort_handle();
        proxy.close().await;
        assert!(accept_task.is_finished(), "the listener outlived close");
        let closed = tokio::time::timeout(Duration::from_secs(2), relayed.read(&mut buf))
            .await
            .expect("relayed connection stayed open after close");
        assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");
        task_a.abort();
        task_held.abort();
        task_b.abort();
        task_open.abort();
    }

    #[tokio::test]
    async fn local_proxy_notifies_once_for_dead_upstream_generation() {
        // The local port of an open outgoing connection refuses connections:
        // nothing listens on it, and it goes to no one else while it is held.
        let (peer_addr, task_peer) = holding_server(b"ready").await;
        let dead = TcpStream::connect(&peer_addr).await.unwrap();
        let dead_addr = dead.local_addr().unwrap().to_string();

        let mut proxy = LocalProxy::bind(0, dead_addr).await.unwrap();
        let _c = TcpStream::connect(&proxy.local_addr).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), proxy.probe_failed(0))
            .await
            .expect("probe_failed did not fire for dead upstream");

        // Stale generation 0 failure must not trigger generation 1.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), proxy.probe_failed(1))
                .await
                .is_err()
        );
        proxy.close().await;
        drop(dead);
        task_peer.abort();
    }
}
