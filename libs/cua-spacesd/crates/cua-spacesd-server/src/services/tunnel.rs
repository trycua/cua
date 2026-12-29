// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `TunnelService` plus its ticket-authenticated WebSockets:
//! `/tunnel` (client→guest TCP forwarding) and `/hotspot` (guest→client
//! reverse-SOCKS egress, replacing the unauthenticated rcdp-socks).

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use cua_proto::env::v1::tunnel_service_server::{TunnelService, TunnelServiceServer};
use cua_proto::env::v1::*;
use cua_spacesd_socks::{Hub, Route};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use tonic::{Code, Request, Response as GrpcResponse, Status};

use crate::auth::{caller, TicketScope};
use crate::context::ServerContext;
use crate::error::{session_not_found, status};
use crate::services::listeners::Listeners;
use crate::services::share_slots::ShareSlots;
use crate::util::{duration, timestamp};

/// Default forward ticket lifetime.
pub const FORWARD_DEFAULT_TTL: Duration = Duration::from_secs(10 * 60);
/// Default hotspot ticket lifetime.
pub const HOTSPOT_DEFAULT_TTL: Duration = Duration::from_secs(60);
/// The capability a guest with the spawn channel advertises.
pub const SPAWN_FEATURE: &str = "spawn";
/// The capability a guest that can be its tree's exit advertises
/// (`StartExit`).
pub const EXIT_FEATURE: &str = "exit";
/// The capability a guest that publishes host ports on its loopback
/// advertises (`StartHostPorts`).
pub const HOST_PORTS_FEATURE: &str = "host_ports";
/// Default host ports ticket lifetime.
pub const HOST_PORTS_DEFAULT_TTL: Duration = Duration::from_secs(60);
/// Default spawn ticket lifetime.
pub const SPAWN_DEFAULT_TTL: Duration = Duration::from_secs(60);
/// The host end every spawn connection is opened to (the host serves its
/// child-Space API there; the name is not dialed).
pub const SPAWN_PEER_HOST: &str = "spawn";
/// How long a stopped session's peer socket may take to end its
/// connections before it is dropped.
const PEER_END_GRACE: Duration = Duration::from_secs(1);

struct Forward {
    id: String,
    host: String,
    port: u16,
    expires_at: SystemTime,
    active: AtomicU32,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    closed: CancellationToken,
}

struct Hotspot {
    id: String,
    socks_address: SocketAddr,
    hub: Hub,
    peer_principal: Mutex<String>,
    attached: Arc<AtomicBool>,
    stop: CancellationToken,
    set_system_proxy: bool,
}

/// The spawn channel: a listener on guest loopback relayed to the host.
struct Spawn {
    id: String,
    address: String,
    hub: Hub,
    stop: CancellationToken,
    files: super::spawn::SpawnFiles,
}

/// Host ports published on guest loopback, carried by the host.
struct HostPorts {
    id: String,
    hub: Hub,
    attached: Arc<AtomicBool>,
    stop: CancellationToken,
}

/// This Space as its tree's exit: a SOCKS5 listener on guest loopback that
/// connects from the Space's own network.
struct Exit {
    socks_address: SocketAddr,
    stop: CancellationToken,
}

/// The only peer socket of a session, from before its upgrade until its
/// teardown: two sockets that open together cannot both have it.
struct PeerClaim(Arc<AtomicBool>);

impl PeerClaim {
    fn take(attached: &Arc<AtomicBool>) -> Option<Self> {
        (!attached.swap(true, Ordering::SeqCst)).then(|| Self(attached.clone()))
    }
}

impl Drop for PeerClaim {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// One kind of listening session: at most one runs.
///
/// Starts and stops hold `turn`, so they never interleave. A listener is
/// spawned only while its session is installed and cancelled when the
/// session is taken out, so with the turn held and no session, every task
/// left is on its way out and [`Self::closed`] ends.
struct Listening<T> {
    session: Mutex<Option<Arc<T>>>,
    turn: tokio::sync::Mutex<()>,
    listeners: Listeners,
}

impl<T> Default for Listening<T> {
    fn default() -> Self {
        Self {
            session: Mutex::default(),
            turn: tokio::sync::Mutex::default(),
            listeners: Listeners::default(),
        }
    }
}

impl<T> Listening<T> {
    fn current(&self) -> Option<Arc<T>> {
        self.session.lock().expect("session").clone()
    }

    /// Takes the session out if it `matches` and runs `end` on it, before
    /// any other session can be installed.
    fn take(&self, matches: impl FnOnce(&T) -> bool, end: impl FnOnce(&T)) -> bool {
        let Ok(ended) = self.try_take(|| Ok::<_, std::convert::Infallible>(()), matches, end);
        ended
    }

    /// Like [`Self::take`], but checks `guard` while holding `session`
    /// before touching or taking the session.
    fn try_take<E>(
        &self,
        guard: impl FnOnce() -> Result<(), E>,
        matches: impl FnOnce(&T) -> bool,
        end: impl FnOnce(&T),
    ) -> Result<bool, E> {
        let mut slot = self.session.lock().expect("session");
        guard()?;
        Ok(match slot.take_if(|s| matches(s)) {
            Some(session) => {
                end(&session);
                true
            }
            None => false,
        })
    }

    /// Waits until the listeners of ended sessions are closed and their
    /// ports free. The caller holds the turn.
    async fn closed(&self) {
        if self.current().is_none() {
            self.listeners.ended().await;
        }
    }
}

/// Revocation snapshot for a single tunnel call: both `TunnelState::revocations`
/// and `ServerContext::session_revocation` must still match when the call runs.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Revocation {
    tunnel: u64,
    sessions: u64,
}

/// State shared by the gRPC service and the WebSocket routes.
#[derive(Clone)]
pub struct TunnelState {
    ctx: ServerContext,
    forwards: Arc<Mutex<HashMap<String, Arc<Forward>>>>,
    hotspot: Arc<Listening<Hotspot>>,
    spawn: Arc<Listening<Spawn>>,
    exit: Arc<Listening<Exit>>,
    host_ports: Arc<Listening<HostPorts>>,
    /// Public TCP shares served from this Space's share slots.
    slots: Arc<ShareSlots>,
    /// How often [`Self::revoke_all`] ran.
    revocations: Arc<AtomicU64>,
}

impl TunnelState {
    /// Creates empty state.
    pub fn new(ctx: ServerContext) -> Self {
        let slots = Arc::new(ShareSlots::with_revocations(ctx.session_revocations()));
        let state = Self {
            ctx,
            forwards: Arc::default(),
            hotspot: Arc::default(),
            spawn: Arc::default(),
            exit: Arc::default(),
            host_ports: Arc::default(),
            slots,
            revocations: Arc::default(),
        };
        // Revoked sessions (token file rotated or emptied): stop every
        // forward, every listener and every public share slot.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let mut revoked = state.ctx.session_revocations();
            let shutdown = state.ctx.shutdown_token();
            let weak = (
                Arc::downgrade(&state.forwards),
                Arc::downgrade(&state.hotspot),
                Arc::downgrade(&state.spawn),
                Arc::downgrade(&state.exit),
                Arc::downgrade(&state.host_ports),
                Arc::downgrade(&state.slots),
            );
            let ctx = state.ctx.clone();
            let revocations = state.revocations.clone();
            handle.spawn(async move {
                loop {
                    tokio::select! {
                        changed = revoked.changed() => if changed.is_err() { return },
                        _ = shutdown.cancelled() => return,
                    }
                    let (
                        Some(forwards),
                        Some(hotspot),
                        Some(spawn),
                        Some(exit),
                        Some(host_ports),
                        Some(slots),
                    ) = (
                        weak.0.upgrade(),
                        weak.1.upgrade(),
                        weak.2.upgrade(),
                        weak.3.upgrade(),
                        weak.4.upgrade(),
                        weak.5.upgrade(),
                    )
                    else {
                        return;
                    };
                    let state = TunnelState {
                        ctx: ctx.clone(),
                        forwards,
                        hotspot,
                        spawn,
                        exit,
                        host_ports,
                        slots,
                        revocations: revocations.clone(),
                    };
                    state.revoke_all();
                }
            });
        }
        state
    }

    /// Closes every forward and every public share slot, stops the hotspot,
    /// the exit, the host ports and the spawn channel (a new token is a new
    /// owner: nothing the old one opened may stay). Never blocks: the
    /// listeners close right after, and a start waits for that. A start
    /// still under way fails.
    pub fn revoke_all(&self) {
        // Before anything is taken out: what a start installs is either
        // taken out below or refused by `not_revoked_since`.
        self.revocations.fetch_add(1, Ordering::SeqCst);
        let slots = self.slots.unpublish_all();
        self.end_spawn(None);
        self.end_exit();
        self.end_host_ports(None);
        let forwards: Vec<_> = self
            .forwards
            .lock()
            .expect("forwards")
            .drain()
            .map(|(_, f)| f)
            .collect();
        for forward in &forwards {
            forward.closed.cancel();
        }
        if self.end_hotspot(None) || !forwards.is_empty() || slots > 0 {
            tracing::info!(forwards = forwards.len(), slots, "tunnel sessions revoked");
        }
    }

    /// The revocations so far; a call reads it first.
    fn revocation(&self) -> Revocation {
        Revocation {
            tunnel: self.revocations.load(Ordering::SeqCst),
            sessions: self.ctx.session_revocation(),
        }
    }

    /// Refuses a call that began before the last revocation. Starts and stops
    /// check it as soon as they have the turn (under `session` when taking or
    /// installing a session), because the session they would touch (or, for
    /// the exit, report) may be the next owner's, and a call queued behind
    /// `turn` must fail closed before the watcher runs [`Self::revoke_all`].
    #[allow(clippy::result_large_err)]
    fn not_revoked_since(&self, revocation: Revocation) -> Result<(), Status> {
        if self.revocation() == revocation {
            return Ok(());
        }
        Err(status(
            Code::Aborted,
            ErrorReason::Unspecified,
            "the session that asked for it was revoked",
        ))
    }

    fn gc_forwards(&self) {
        let now = SystemTime::now();
        self.forwards
            .lock()
            .expect("forwards")
            .retain(|_, f| f.expires_at > now || f.active.load(Ordering::SeqCst) > 0);
    }

    fn cancel_host_ports(h: &HostPorts) {
        h.stop.cancel();
        tracing::info!(session = %h.id, "host ports stopped");
    }

    fn cancel_exit(exit: &Exit) {
        exit.stop.cancel();
        tracing::info!(address = %exit.socks_address, "exit stopped");
    }

    fn cancel_spawn(&self, spawn: &Spawn) {
        spawn.stop.cancel();
        spawn.files.remove();
        self.ctx.update_init(|state| state.spawn_env.clear());
        tracing::info!(spawn = %spawn.id, "spawn channel stopped");
    }

    fn cancel_hotspot(&self, hotspot: &Hotspot) {
        hotspot.stop.cancel();
        if hotspot.set_system_proxy {
            self.ctx.update_init(|state| state.proxy_env.clear());
        }
        tracing::info!(hotspot = %hotspot.id, "hotspot stopped");
    }

    fn end_host_ports(&self, id: Option<&str>) -> bool {
        self.host_ports
            .take(|h| id.is_none_or(|id| h.id == id), Self::cancel_host_ports)
    }

    fn end_exit(&self) -> bool {
        self.exit.take(|_| true, Self::cancel_exit)
    }

    fn end_spawn(&self, id: Option<&str>) -> bool {
        self.spawn
            .take(|s| id.is_none_or(|id| s.id == id), |s| self.cancel_spawn(s))
    }

    fn end_hotspot(&self, id: Option<&str>) -> bool {
        self.hotspot.take(
            |h| id.is_none_or(|id| h.id == id),
            |h| self.cancel_hotspot(h),
        )
    }

    /// Stops `listening` when `matches`, unless a revocation ran since
    /// `revocation`, and returns once its ports are free.
    async fn stop_listening<T>(
        &self,
        listening: &Listening<T>,
        revocation: Revocation,
        matches: impl FnOnce(&T) -> bool,
        end: impl FnOnce(&T),
    ) -> Result<bool, Status> {
        let _turn = listening.turn.lock().await;
        let ended = listening.try_take(|| self.not_revoked_since(revocation), matches, end)?;
        listening.closed().await;
        Ok(ended)
    }

    /// Stops the host ports (only session `id`, if given) and returns once
    /// their ports are free. Fails if a revocation ran since `revocation`.
    async fn stop_host_ports(
        &self,
        id: Option<&str>,
        revocation: Revocation,
    ) -> Result<bool, Status> {
        self.stop_listening(
            &self.host_ports,
            revocation,
            |h| id.is_none_or(|id| h.id == id),
            Self::cancel_host_ports,
        )
        .await
    }

    /// Stops the exit and returns once its port is free. Fails if a revocation
    /// ran since `revocation`.
    async fn stop_exit(&self, revocation: Revocation) -> Result<bool, Status> {
        self.stop_listening(&self.exit, revocation, |_| true, Self::cancel_exit)
            .await
    }

    /// Stops the spawn channel (only `id`, if given) and returns once its
    /// port is free. Fails if a revocation ran since `revocation`.
    async fn stop_spawn(&self, id: Option<&str>, revocation: Revocation) -> Result<bool, Status> {
        self.stop_listening(
            &self.spawn,
            revocation,
            |s| id.is_none_or(|id| s.id == id),
            |s| self.cancel_spawn(s),
        )
        .await
    }

    /// Stops the hotspot (only `id`, if given) and returns once its port is
    /// free. Fails if a revocation ran since `revocation`.
    async fn stop_hotspot(&self, id: Option<&str>, revocation: Revocation) -> Result<bool, Status> {
        self.stop_listening(
            &self.hotspot,
            revocation,
            |h| id.is_none_or(|id| h.id == id),
            |h| self.cancel_hotspot(h),
        )
        .await
    }
}

/// Addresses of the guest's own interfaces.
fn own_addresses() -> Vec<IpAddr> {
    let networks = sysinfo::Networks::new_with_refreshed_list();
    networks
        .values()
        .flat_map(|data| {
            data.ip_networks()
                .iter()
                .map(|n| n.addr)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Forward targets are limited to loopback and the guest's own addresses.
fn allowed_forward_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(ip) if ip.is_loopback() => true,
        Ok(ip) => own_addresses().contains(&ip),
        Err(_) => false,
    }
}

fn bypass_matches(bypass: &[String], host: &str) -> bool {
    let ip = host.parse::<IpAddr>().ok();
    bypass.iter().any(|rule| {
        if let (Some(ip), Some((net, bits))) = (ip, rule.split_once('/')) {
            if let (Ok(net), Ok(bits)) = (net.parse::<IpAddr>(), bits.parse::<u32>()) {
                return cidr_contains(net, bits, ip);
            }
        }
        let suffix = rule.trim_start_matches('.').to_ascii_lowercase();
        let host = host.to_ascii_lowercase();
        host == suffix || host.ends_with(&format!(".{suffix}"))
    })
}

fn cidr_contains(net: IpAddr, bits: u32, ip: IpAddr) -> bool {
    match (net, ip) {
        (IpAddr::V4(n), IpAddr::V4(i)) if bits <= 32 => {
            let mask = if bits == 0 {
                0
            } else {
                u32::MAX << (32 - bits)
            };
            u32::from(n) & mask == u32::from(i) & mask
        }
        (IpAddr::V6(n), IpAddr::V6(i)) if bits <= 128 => {
            let mask = if bits == 0 {
                0
            } else {
                u128::MAX << (128 - bits)
            };
            u128::from(n) & mask == u128::from(i) & mask
        }
        _ => false,
    }
}

pub(crate) fn ticket_path(base: &str, ticket: &str) -> String {
    format!(
        "{base}?ticket={}",
        percent_encoding::utf8_percent_encode(ticket, percent_encoding::NON_ALPHANUMERIC)
    )
}

/// The gRPC service.
#[derive(Clone)]
pub struct TunnelServiceImpl {
    state: TunnelState,
}

impl TunnelServiceImpl {
    /// Creates the service.
    pub fn new(state: TunnelState) -> Self {
        Self { state }
    }

    /// Tonic server.
    pub fn into_server(self) -> TunnelServiceServer<Self> {
        TunnelServiceServer::new(self)
    }
}

#[tonic::async_trait]
impl TunnelService for TunnelServiceImpl {
    async fn forward(
        &self,
        request: Request<ForwardRequest>,
    ) -> Result<GrpcResponse<ForwardResponse>, Status> {
        let revocation = self.state.revocation();
        let caller = caller(&request);
        let issued = caller.account.as_ref().map(|a| a.issued_at);
        let principal = caller.principal;
        let body = request.into_inner();
        if body.port == 0 || body.port > u16::MAX as u32 {
            return Err(crate::error::invalid("port must be 1-65535"));
        }
        let host = if body.host.is_empty() {
            "127.0.0.1".to_owned()
        } else {
            body.host
        };
        // On a machine that does not share its desktop, a relayed caller
        // reaches only the routed Spaces it may use, by their loopback port.
        if caller.host_only {
            let account = caller.account.as_ref();
            let ok = (host.eq_ignore_ascii_case("localhost")
                || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
                && crate::host_spaces::routed_port_allowed(
                    body.port as u16,
                    account.map(|a| a.account.as_str()).unwrap_or_default(),
                    account.is_some_and(|a| a.role == "owner"),
                );
            if !ok {
                return Err(status(
                    Code::PermissionDenied,
                    ErrorReason::PermissionDenied,
                    format!(
                        "this machine does not share its desktop: only the port of a routed Space \
                         you may use can be forwarded, not {}",
                        body.port
                    ),
                ));
            }
        }
        if !allowed_forward_host(&host) {
            return Err(status(
                Code::PermissionDenied,
                ErrorReason::PermissionDenied,
                format!(
                    "forwarding is limited to loopback and the guest's own addresses, not {host:?}"
                ),
            ));
        }
        let ttl = duration(body.ttl.as_ref())
            .filter(|d| !d.is_zero())
            .unwrap_or(FORWARD_DEFAULT_TTL);
        let id = format!("fwd-{}", crate::util::random_id(9));
        let (ticket, expires_at) = self.state.ctx.mint_ticket_issued(
            TicketScope::Tunnel,
            &id,
            principal.as_ref(),
            issued,
            ttl,
        );
        self.state.gc_forwards();
        let mut forwards = self.state.forwards.lock().expect("forwards");
        self.state.not_revoked_since(revocation)?;
        forwards.insert(
            id.clone(),
            Arc::new(Forward {
                id: id.clone(),
                host,
                port: body.port as u16,
                expires_at,
                active: AtomicU32::new(0),
                bytes_in: AtomicU64::new(0),
                bytes_out: AtomicU64::new(0),
                closed: CancellationToken::new(),
            }),
        );
        drop(forwards);
        Ok(GrpcResponse::new(ForwardResponse {
            forward_id: id,
            ws_path: ticket_path(cua_proto::metadata::TUNNEL_WS_PATH, &ticket),
            ticket,
            expires_at: Some(timestamp(expires_at)),
        }))
    }

    async fn list_forwards(
        &self,
        _request: Request<ListForwardsRequest>,
    ) -> Result<GrpcResponse<ListForwardsResponse>, Status> {
        self.state.gc_forwards();
        let forwards = self
            .state
            .forwards
            .lock()
            .expect("forwards")
            .values()
            .map(|f| ForwardInfo {
                forward_id: f.id.clone(),
                host: f.host.clone(),
                port: f.port as u32,
                active_connections: f.active.load(Ordering::SeqCst),
                bytes_in: f.bytes_in.load(Ordering::Relaxed),
                bytes_out: f.bytes_out.load(Ordering::Relaxed),
                expires_at: Some(timestamp(f.expires_at)),
            })
            .collect();
        Ok(GrpcResponse::new(ListForwardsResponse { forwards }))
    }

    async fn close_forward(
        &self,
        request: Request<CloseForwardRequest>,
    ) -> Result<GrpcResponse<CloseForwardResponse>, Status> {
        let id = request.into_inner().forward_id;
        let forward = self
            .state
            .forwards
            .lock()
            .expect("forwards")
            .remove(&id)
            .ok_or_else(|| session_not_found("forward", &id))?;
        forward.closed.cancel();
        Ok(GrpcResponse::new(CloseForwardResponse {}))
    }

    async fn start_hotspot(
        &self,
        request: Request<StartHotspotRequest>,
    ) -> Result<GrpcResponse<StartHotspotResponse>, Status> {
        let revocation = self.state.revocation();
        let caller = caller(&request);
        let issued = caller.account.as_ref().map(|a| a.issued_at);
        let principal = caller.principal;
        let body = request.into_inner();
        let port = match body.socks_port {
            0 => 1080,
            p if p > u16::MAX as u32 => {
                return Err(crate::error::invalid("socks_port out of range"))
            }
            p => p as u16,
        };
        let _turn = self.state.hotspot.turn.lock().await;
        self.state.not_revoked_since(revocation)?;
        self.state.end_hotspot(None);
        self.state.hotspot.closed().await;
        let hold = self.state.hotspot.listeners.hold();
        let listener = hold.bind(("127.0.0.1", port)).await.map_err(|e| {
            status(
                Code::FailedPrecondition,
                ErrorReason::Unspecified,
                format!("cannot bind the SOCKS listener on 127.0.0.1:{port}: {e}"),
            )
        })?;
        let socks_address = listener
            .local_addr()
            .map_err(|e| crate::error::internal(e.to_string()))?;
        let id = format!("hs-{}", crate::util::random_id(9));
        let hub = Hub::new();
        let stop = CancellationToken::new();
        let bypass = body.bypass.clone();
        let policy: cua_spacesd_socks::Policy = Arc::new(move |host: &str, _port| {
            if bypass_matches(&bypass, host) {
                Route::Direct
            } else {
                Route::Peer
            }
        });
        let ttl = duration(body.ticket_ttl.as_ref())
            .filter(|d| !d.is_zero())
            .unwrap_or(HOTSPOT_DEFAULT_TTL);
        let (ticket, _) = self.state.ctx.mint_ticket_issued(
            TicketScope::Hotspot,
            &id,
            principal.as_ref(),
            issued,
            ttl,
        );
        let mut session = self.state.hotspot.session.lock().expect("session");
        self.state.not_revoked_since(revocation)?;
        if body.set_system_proxy {
            let proxy = format!("socks5h://{socks_address}");
            let no_proxy = body.bypass.join(",");
            self.state.ctx.update_init(|state| {
                state.proxy_env.clear();
                for key in [
                    "ALL_PROXY",
                    "all_proxy",
                    "HTTPS_PROXY",
                    "https_proxy",
                    "HTTP_PROXY",
                    "http_proxy",
                ] {
                    state.proxy_env.insert(key.into(), proxy.clone());
                }
                if !no_proxy.is_empty() {
                    state.proxy_env.insert("NO_PROXY".into(), no_proxy.clone());
                    state.proxy_env.insert("no_proxy".into(), no_proxy);
                }
            });
        }
        {
            let (hub, stop) = (hub.clone(), stop.clone());
            hold.spawn(async move {
                tokio::select! {
                    result = cua_spacesd_socks::serve_socks(listener, hub, policy) => {
                        if let Err(error) = result {
                            tracing::warn!(%error, "hotspot SOCKS listener failed");
                        }
                    }
                    _ = stop.cancelled() => {}
                }
            });
        }
        *session = Some(Arc::new(Hotspot {
            id: id.clone(),
            socks_address,
            hub,
            peer_principal: Mutex::new(String::new()),
            attached: Arc::default(),
            stop,
            set_system_proxy: body.set_system_proxy,
        }));
        drop(session);
        Ok(GrpcResponse::new(StartHotspotResponse {
            hotspot_id: id,
            ws_path: ticket_path(cua_proto::metadata::HOTSPOT_WS_PATH, &ticket),
            ticket,
            socks_address: socks_address.to_string(),
        }))
    }

    async fn stop_hotspot(
        &self,
        request: Request<StopHotspotRequest>,
    ) -> Result<GrpcResponse<StopHotspotResponse>, Status> {
        let revocation = self.state.revocation();
        let id = request.into_inner().hotspot_id;
        if !self.state.stop_hotspot(Some(&id), revocation).await? {
            return Err(session_not_found("hotspot", &id));
        }
        Ok(GrpcResponse::new(StopHotspotResponse {}))
    }

    async fn get_hotspot_status(
        &self,
        _request: Request<GetHotspotStatusRequest>,
    ) -> Result<GrpcResponse<GetHotspotStatusResponse>, Status> {
        let hotspot = self.state.hotspot.current();
        let Some(hotspot) = hotspot else {
            return Ok(GrpcResponse::new(GetHotspotStatusResponse {
                state: HotspotState::Stopped as i32,
                ..Default::default()
            }));
        };
        let stats = hotspot.hub.stats();
        let peer_principal_id = hotspot.peer_principal.lock().expect("peer").clone();
        Ok(GrpcResponse::new(GetHotspotStatusResponse {
            state: if hotspot.hub.is_connected() {
                HotspotState::Active
            } else {
                HotspotState::WaitingForPeer
            } as i32,
            hotspot_id: hotspot.id.clone(),
            peer_principal_id,
            socks_address: hotspot.socks_address.to_string(),
            active_connections: stats.active_connections.load(Ordering::SeqCst),
            bytes_out: stats.bytes_out.load(Ordering::Relaxed),
            bytes_in: stats.bytes_in.load(Ordering::Relaxed),
        }))
    }

    async fn start_exit(
        &self,
        request: Request<StartExitRequest>,
    ) -> Result<GrpcResponse<StartExitResponse>, Status> {
        let revocation = self.state.revocation();
        let _turn = self.state.exit.turn.lock().await;
        self.state.not_revoked_since(revocation)?;
        if let Some(exit) = self.state.exit.current() {
            return Ok(GrpcResponse::new(StartExitResponse {
                socks_address: exit.socks_address.to_string(),
            }));
        }
        let port = match request.into_inner().socks_port {
            p if p > u16::MAX as u32 => {
                return Err(crate::error::invalid("socks_port out of range"))
            }
            p => p as u16,
        };
        self.state.exit.closed().await;
        let hold = self.state.exit.listeners.hold();
        let listener = hold.bind(("127.0.0.1", port)).await.map_err(|e| {
            status(
                Code::FailedPrecondition,
                ErrorReason::Unspecified,
                format!("cannot bind the exit's listener on 127.0.0.1:{port}: {e}"),
            )
        })?;
        let socks_address = listener
            .local_addr()
            .map_err(|e| crate::error::internal(e.to_string()))?;
        let stop = CancellationToken::new();
        // Every connection leaves from this Space's own network: what it may
        // reach is what its host's rules let it.
        let policy: cua_spacesd_socks::Policy = Arc::new(|_, _| Route::Direct);
        let mut session = self.state.exit.session.lock().expect("session");
        self.state.not_revoked_since(revocation)?;
        {
            let stop = stop.clone();
            hold.spawn(async move {
                tokio::select! {
                    result = cua_spacesd_socks::serve_socks(listener, Hub::new(), policy) => {
                        if let Err(error) = result {
                            tracing::warn!(%error, "exit SOCKS listener failed");
                        }
                    }
                    _ = stop.cancelled() => {}
                }
            });
        }
        tracing::info!(address = %socks_address, "exit started");
        *session = Some(Arc::new(Exit {
            socks_address,
            stop,
        }));
        drop(session);
        Ok(GrpcResponse::new(StartExitResponse {
            socks_address: socks_address.to_string(),
        }))
    }

    async fn stop_exit(
        &self,
        _request: Request<StopExitRequest>,
    ) -> Result<GrpcResponse<StopExitResponse>, Status> {
        let revocation = self.state.revocation();
        self.state.stop_exit(revocation).await?;
        Ok(GrpcResponse::new(StopExitResponse {}))
    }

    async fn start_host_ports(
        &self,
        request: Request<StartHostPortsRequest>,
    ) -> Result<GrpcResponse<StartHostPortsResponse>, Status> {
        let revocation = self.state.revocation();
        let caller = caller(&request);
        // Only the host that runs this Space carries its host ports.
        if !caller.token_verified || caller.account.is_some() || caller.viewer.is_some() {
            return Err(status(
                Code::PermissionDenied,
                ErrorReason::Unspecified,
                "only the host that runs this Space may publish its host ports",
            ));
        }
        let mut body = request.into_inner();
        // A port listed twice would find its own first listener in the way.
        let mut seen = HashSet::new();
        body.ports.retain(|port| seen.insert(*port));
        if body.ports.len() > 64 {
            return Err(crate::error::invalid("at most 64 host ports"));
        }
        let _turn = self.state.host_ports.turn.lock().await;
        self.state.not_revoked_since(revocation)?;
        self.state.end_host_ports(None);
        self.state.host_ports.closed().await;
        let id = format!("hp-{}", crate::util::random_id(9));
        let hub = Hub::new();
        let stop = CancellationToken::new();
        let hold = self.state.host_ports.listeners.hold();
        let mut listeners = Vec::new();
        let mut skipped = Vec::new();
        for port in body.ports {
            let Ok(p) = u16::try_from(port) else {
                skipped.push(HostPortSkipped {
                    port,
                    reason: "not a port".into(),
                });
                continue;
            };
            if p == 0 {
                continue;
            }
            match hold.bind(("127.0.0.1", p)).await {
                Ok(listener) => listeners.push((p, listener)),
                Err(e) => skipped.push(HostPortSkipped {
                    port,
                    reason: if e.kind() == std::io::ErrorKind::AddrInUse {
                        "something in the Space listens there".into()
                    } else {
                        e.to_string()
                    },
                }),
            }
        }
        let ttl = duration(body.ticket_ttl.as_ref())
            .filter(|d| !d.is_zero())
            .unwrap_or(HOST_PORTS_DEFAULT_TTL);
        let (ticket, _) = self.state.ctx.mint_ticket_issued(
            TicketScope::HostPorts,
            &id,
            caller.principal.as_ref(),
            None,
            ttl,
        );
        let listening: Vec<u32> = listeners.iter().map(|(p, _)| u32::from(*p)).collect();
        let mut session = self.state.host_ports.session.lock().expect("session");
        self.state.not_revoked_since(revocation)?;
        for (p, listener) in listeners {
            let (hub, stop) = (hub.clone(), stop.clone());
            hold.spawn(async move {
                tokio::select! {
                    r = cua_spacesd_socks::serve_forward(listener, hub, "127.0.0.1".into(), p) => {
                        if let Err(error) = r {
                            tracing::warn!(%error, port = p, "host port listener failed");
                        }
                    }
                    _ = stop.cancelled() => {}
                }
            });
        }
        *session = Some(Arc::new(HostPorts {
            id: id.clone(),
            hub,
            attached: Arc::default(),
            stop,
        }));
        drop(session);
        tracing::info!(session = %id, ?listening, "host ports published");
        Ok(GrpcResponse::new(StartHostPortsResponse {
            session_id: id,
            ws_path: ticket_path(cua_proto::metadata::HOST_PORTS_WS_PATH, &ticket),
            ticket,
            listening,
            skipped,
        }))
    }

    async fn stop_host_ports(
        &self,
        _request: Request<StopHostPortsRequest>,
    ) -> Result<GrpcResponse<StopHostPortsResponse>, Status> {
        let revocation = self.state.revocation();
        self.state.stop_host_ports(None, revocation).await?;
        Ok(GrpcResponse::new(StopHostPortsResponse {}))
    }

    async fn start_spawn(
        &self,
        request: Request<StartSpawnRequest>,
    ) -> Result<GrpcResponse<StartSpawnResponse>, Status> {
        let revocation = self.state.revocation();
        let caller = caller(&request);
        // Only the host that runs this Space: it holds the Space's own
        // token. A relayed account, a viewer or a share never may (they
        // would put themselves between the Space and its host).
        if !caller.token_verified || caller.account.is_some() || caller.viewer.is_some() {
            return Err(status(
                Code::PermissionDenied,
                ErrorReason::Unspecified,
                "only the host that runs this Space may start its spawn channel",
            ));
        }
        let body = request.into_inner();
        if body.capability.trim().is_empty() {
            return Err(crate::error::invalid("capability is required"));
        }
        let _turn = self.state.spawn.turn.lock().await;
        self.state.not_revoked_since(revocation)?;
        self.state.end_spawn(None);
        self.state.spawn.closed().await;
        let dir = super::spawn::choose_dir().map_err(|e| {
            status(
                Code::FailedPrecondition,
                ErrorReason::Unspecified,
                format!("no private directory for the spawn files: {e}"),
            )
        })?;
        let hold = self.state.spawn.listeners.hold();
        let listener = hold
            .bind(("127.0.0.1", 0))
            .await
            .map_err(|e| crate::error::internal(format!("spawn listener: {e}")))?;
        let local = listener
            .local_addr()
            .map_err(|e| crate::error::internal(e.to_string()))?;
        let address = format!("http://{local}");
        let files = super::spawn::SpawnFiles::write(&dir, body.capability.trim(), &address)
            .map_err(|e| crate::error::internal(format!("spawn files: {e}")))?;
        let id = format!("sp-{}", crate::util::random_id(9));
        let hub = Hub::new();
        let stop = CancellationToken::new();
        let token_path = files.token.to_string_lossy().into_owned();
        let address_path = files.address.to_string_lossy().into_owned();
        let ttl = duration(body.ticket_ttl.as_ref())
            .filter(|d| !d.is_zero())
            .unwrap_or(SPAWN_DEFAULT_TTL);
        let (ticket, _) = self.state.ctx.mint_ticket_issued(
            TicketScope::Spawn,
            &id,
            caller.principal.as_ref(),
            None,
            ttl,
        );
        let mut session = self.state.spawn.session.lock().expect("session");
        if let Err(revoked) = self.state.not_revoked_since(revocation) {
            files.remove();
            return Err(revoked);
        }
        {
            let (hub, stop) = (hub.clone(), stop.clone());
            hold.spawn(async move {
                tokio::select! {
                    r = cua_spacesd_socks::serve_forward(listener, hub, SPAWN_PEER_HOST.into(), 0) => {
                        if let Err(error) = r {
                            tracing::warn!(%error, "spawn listener failed");
                        }
                    }
                    _ = stop.cancelled() => {}
                }
            });
        }
        self.state.ctx.update_init(|state| {
            state.spawn_env.clear();
            state
                .spawn_env
                .insert(super::spawn::ENV_ADDRESS.into(), address.clone());
            state
                .spawn_env
                .insert(super::spawn::ENV_TOKEN_FILE.into(), token_path.clone());
            if !body.space_id.is_empty() {
                state
                    .spawn_env
                    .insert(super::spawn::ENV_SPACE.into(), body.space_id.clone());
            }
        });
        *session = Some(Arc::new(Spawn {
            id: id.clone(),
            address: address.clone(),
            hub,
            stop,
            files,
        }));
        drop(session);
        tracing::info!(spawn = %id, %address, "spawn channel started");
        Ok(GrpcResponse::new(StartSpawnResponse {
            spawn_id: id,
            ws_path: ticket_path(cua_proto::metadata::SPAWN_WS_PATH, &ticket),
            ticket,
            address,
            token_path,
            address_path,
        }))
    }

    async fn stop_spawn(
        &self,
        request: Request<StopSpawnRequest>,
    ) -> Result<GrpcResponse<StopSpawnResponse>, Status> {
        let revocation = self.state.revocation();
        let caller = caller(&request);
        if !caller.token_verified || caller.account.is_some() || caller.viewer.is_some() {
            return Err(status(
                Code::PermissionDenied,
                ErrorReason::Unspecified,
                "only the host that runs this Space may stop its spawn channel",
            ));
        }
        let id = request.into_inner().spawn_id;
        let id = (!id.is_empty()).then_some(id);
        if !self.state.stop_spawn(id.as_deref(), revocation).await? && id.is_some() {
            return Err(session_not_found("spawn", id.as_deref().unwrap_or("")));
        }
        Ok(GrpcResponse::new(StopSpawnResponse {}))
    }

    async fn get_spawn_status(
        &self,
        _request: Request<GetSpawnStatusRequest>,
    ) -> Result<GrpcResponse<GetSpawnStatusResponse>, Status> {
        let spawn = self.state.spawn.current();
        let Some(spawn) = spawn else {
            return Ok(GrpcResponse::new(GetSpawnStatusResponse::default()));
        };
        Ok(GrpcResponse::new(GetSpawnStatusResponse {
            started: true,
            attached: spawn.hub.is_connected(),
            spawn_id: spawn.id.clone(),
            address: spawn.address.clone(),
            active_connections: spawn.hub.stats().active_connections.load(Ordering::Relaxed),
        }))
    }

    async fn publish_share_slot(
        &self,
        request: Request<PublishShareSlotRequest>,
    ) -> Result<GrpcResponse<PublishShareSlotResponse>, Status> {
        let revocations = self.state.slots.revocation();
        let caller = caller(&request);
        // The Space's host (its token) or its owner through the relay;
        // never a viewer or someone it is shared with.
        let owner = caller.token_verified && caller.account.is_none()
            || caller.account.as_ref().is_some_and(|a| a.role == "owner");
        if !owner || caller.viewer.is_some() {
            return Err(status(
                Code::PermissionDenied,
                ErrorReason::Unspecified,
                "only the Space's owner may share its ports publicly",
            ));
        }
        let r = request.into_inner();
        let spec = super::share_slots::check(
            super::share_slots::slot_range(),
            r.slot,
            r.port,
            &r.allow,
            &r.expect_hosts,
            duration(r.ttl.as_ref()),
            r.max_bytes,
        )
        .map_err(|m| status(Code::InvalidArgument, ErrorReason::Unspecified, &m))?;
        let slot = spec.slot;
        let expires = self
            .state
            .slots
            .publish_since(spec, revocations)
            .await
            .map_err(|e| publish_failed(slot, &e))?;
        Ok(GrpcResponse::new(PublishShareSlotResponse {
            slot: u32::from(slot),
            expires_at: Some(timestamp(expires)),
        }))
    }

    async fn unpublish_share_slot(
        &self,
        request: Request<UnpublishShareSlotRequest>,
    ) -> Result<GrpcResponse<UnpublishShareSlotResponse>, Status> {
        let revocations = self.state.slots.revocation();
        let caller = caller(&request);
        let owner = caller.token_verified && caller.account.is_none()
            || caller.account.as_ref().is_some_and(|a| a.role == "owner");
        if !owner || caller.viewer.is_some() {
            return Err(status(
                Code::PermissionDenied,
                ErrorReason::Unspecified,
                "only the Space's owner may stop sharing its ports",
            ));
        }
        let slot = u16::try_from(request.into_inner().slot).map_err(|_| {
            status(
                Code::InvalidArgument,
                ErrorReason::Unspecified,
                "slot out of range",
            )
        })?;
        self.state
            .slots
            .unpublish_since(slot, revocations)
            .await
            .map_err(|e| unpublish_failed(slot, &e))?;
        Ok(GrpcResponse::new(UnpublishShareSlotResponse {}))
    }

    async fn list_share_slots(
        &self,
        request: Request<cua_proto::env::v1::ListShareSlotsRequest>,
    ) -> Result<GrpcResponse<cua_proto::env::v1::ListShareSlotsResponse>, Status> {
        let caller = caller(&request);
        let owner = caller.token_verified && caller.account.is_none()
            || caller.account.as_ref().is_some_and(|a| a.role == "owner");
        if !owner || caller.viewer.is_some() {
            return Err(status(
                Code::PermissionDenied,
                ErrorReason::Unspecified,
                "only the Space's owner may list its share slots",
            ));
        }
        let slots = self
            .state
            .slots
            .stats()
            .into_iter()
            .map(|s| cua_proto::env::v1::ShareSlot {
                slot: u32::from(s.slot),
                port: u32::from(s.port),
                bytes: s.bytes,
                max_bytes: s.max_bytes,
                connections: s.connections,
                expires_at: Some(timestamp(s.expires)),
            })
            .collect();
        Ok(GrpcResponse::new(
            cua_proto::env::v1::ListShareSlotsResponse { slots },
        ))
    }
}

/// The status of a failed publish of `slot`.
fn publish_failed(slot: u16, error: &std::io::Error) -> Status {
    slot_failed("serve", slot, error)
}

/// The status of a failed unpublish of `slot`.
fn unpublish_failed(slot: u16, error: &std::io::Error) -> Status {
    slot_failed("unpublish", slot, error)
}

fn slot_failed(action: &str, slot: u16, error: &std::io::Error) -> Status {
    let code = match error.kind() {
        // Revoked meanwhile, as `not_revoked_since` reports it.
        std::io::ErrorKind::ConnectionAborted => Code::Aborted,
        _ => Code::Unavailable,
    };
    status(
        code,
        ErrorReason::Unspecified,
        format!("cannot {action} slot {slot}: {error}"),
    )
}

pub(crate) fn refuse(error: crate::auth::TicketError) -> Response {
    (StatusCode::UNAUTHORIZED, error.to_string()).into_response()
}

pub(crate) fn with_protocol(
    upgrade: WebSocketUpgrade,
    subprotocol: Option<String>,
) -> WebSocketUpgrade {
    match subprotocol {
        Some(p) => upgrade.protocols([p]),
        None => upgrade,
    }
}

/// `GET /tunnel?ticket=…` (WebSocket): one TCP connection to the forward's
/// target; binary frames carry the byte stream both ways.
pub async fn tunnel_ws(
    State(state): State<TunnelState>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let (claims, subprotocol) =
        match state
            .ctx
            .validate_request_ticket(&uri, &headers, TicketScope::Tunnel)
        {
            Ok(v) => v,
            Err(e) => return refuse(e),
        };
    let forward = state
        .forwards
        .lock()
        .expect("forwards")
        .get(&claims.resource)
        .cloned();
    let Some(forward) = forward else {
        return (StatusCode::GONE, "forward closed").into_response();
    };
    let target = match tokio::net::TcpStream::connect((forward.host.as_str(), forward.port)).await {
        Ok(t) => t,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("connect {}:{}: {e}", forward.host, forward.port),
            )
                .into_response()
        }
    };
    let _ = target.set_nodelay(true);
    with_protocol(upgrade, subprotocol)
        .max_message_size(16 * 1024 * 1024)
        .on_upgrade(move |socket| splice_tcp(socket, target, forward))
}

async fn splice_tcp(socket: WebSocket, target: tokio::net::TcpStream, forward: Arc<Forward>) {
    forward.active.fetch_add(1, Ordering::SeqCst);
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (mut tcp_rx, mut tcp_tx) = target.into_split();
    let closed = forward.closed.clone();
    let up = {
        let forward = forward.clone();
        async move {
            let mut target_reads = true;
            while let Some(Ok(message)) = ws_rx.next().await {
                match message {
                    // The target reads no more but may still be sending: only
                    // the client leaving, or the target hanging up, ends this.
                    Message::Binary(_) if !target_reads => {}
                    Message::Binary(data) => {
                        forward
                            .bytes_in
                            .fetch_add(data.len() as u64, Ordering::Relaxed);
                        target_reads = tcp_tx.write_all(&data).await.is_ok();
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            let _ = tcp_tx.shutdown().await;
        }
    };
    let down = {
        let forward = forward.clone();
        async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match tcp_rx.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        forward.bytes_out.fetch_add(n as u64, Ordering::Relaxed);
                        if ws_tx
                            .send(Message::Binary(bytes::Bytes::copy_from_slice(&buf[..n])))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            let _ = ws_tx.send(Message::Close(None)).await;
        }
    };
    let spliced = async {
        tokio::pin!(up);
        tokio::pin!(down);
        tokio::select! {
            // The target is done and the client has been told: what it had
            // already sent still goes through, up to its own close.
            _ = &mut down => up.await,
            // The client left and takes nothing more. A target that never
            // hangs up must not hold the connection, and with it the forward,
            // forever.
            _ = &mut up => {
                let _ = tokio::time::timeout(TARGET_LINGER, down).await;
            }
        }
    };
    tokio::select! {
        _ = spliced => {}
        _ = closed.cancelled() => {}
    }
    forward.active.fetch_sub(1, Ordering::SeqCst);
}

/// How long a forward's target gets to finish once its client is gone.
const TARGET_LINGER: Duration = Duration::from_secs(10);

/// Serves `socket` as `hub`'s peer until it closes or `stop`. A stop ends
/// the peer's messages rather than the hub's loop, so the hub also closes
/// the connections it carries and lets go of the socket.
async fn serve_peer(socket: WebSocket, hub: &Hub, stop: &CancellationToken) {
    let (ws_tx, ws_rx) = socket.split();
    let source = ws_rx
        .take_while(|m| futures_util::future::ready(!matches!(m, Err(_) | Ok(Message::Close(_)))))
        .filter_map(|m| async move {
            match m {
                Ok(Message::Binary(data)) => Some(data.to_vec()),
                _ => None,
            }
        })
        .take_until(stop.clone().cancelled_owned());
    let sink = ws_tx
        .with(|data: Vec<u8>| async move { Ok::<_, axum::Error>(Message::Binary(data.into())) });
    tokio::select! {
        _ = hub.run_peer(Box::pin(source), Box::pin(sink)) => {}
        // A connection whose client does not read can hold the loop.
        _ = async {
            stop.cancelled().await;
            tokio::time::sleep(PEER_END_GRACE).await;
        } => {}
    }
}

/// `GET /hotspot?ticket=…` (WebSocket): attaches the caller as the egress
/// peer; the hotspot stops when this socket closes.
pub async fn hotspot_ws(
    State(state): State<TunnelState>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let revocation = state.revocation();
    let (claims, subprotocol) =
        match state
            .ctx
            .validate_request_ticket(&uri, &headers, TicketScope::Hotspot)
        {
            Ok(v) => v,
            Err(e) => return refuse(e),
        };
    let hotspot = state.hotspot.current();
    let Some(hotspot) = hotspot.filter(|h| h.id == claims.resource) else {
        return (StatusCode::GONE, "hotspot stopped").into_response();
    };
    let Some(claim) = PeerClaim::take(&hotspot.attached) else {
        return (StatusCode::CONFLICT, "a peer is already attached").into_response();
    };
    *hotspot.peer_principal.lock().expect("peer") = claims.principal_id.clone();
    with_protocol(upgrade, subprotocol)
        .max_message_size(16 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            let _claim = claim;
            serve_peer(socket, &hotspot.hub, &hotspot.stop).await;
            let _ = state.stop_hotspot(Some(&hotspot.id), revocation).await;
        })
}

/// `/hostports`: the host's end of the published host ports; they stop
/// when this socket closes.
pub async fn host_ports_ws(
    State(state): State<TunnelState>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let revocation = state.revocation();
    let (claims, subprotocol) =
        match state
            .ctx
            .validate_request_ticket(&uri, &headers, TicketScope::HostPorts)
        {
            Ok(v) => v,
            Err(e) => return refuse(e),
        };
    let session = state.host_ports.current();
    let Some(session) = session.filter(|s| s.id == claims.resource) else {
        return (StatusCode::GONE, "host ports stopped").into_response();
    };
    let Some(claim) = PeerClaim::take(&session.attached) else {
        return (StatusCode::CONFLICT, "a peer is already attached").into_response();
    };
    with_protocol(upgrade, subprotocol)
        .max_message_size(16 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            let _claim = claim;
            serve_peer(socket, &session.hub, &session.stop).await;
            // By id: a newer session is not this socket's to stop.
            let _ = state.stop_host_ports(Some(&session.id), revocation).await;
        })
}

/// `GET /spawn?ticket=…` (WebSocket): attaches the host as the peer of the
/// spawn listener; the listener refuses connections while it is detached.
/// A newer host socket replaces an older one (a host that restarted).
pub async fn spawn_ws(
    State(state): State<TunnelState>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let (claims, subprotocol) =
        match state
            .ctx
            .validate_request_ticket(&uri, &headers, TicketScope::Spawn)
        {
            Ok(v) => v,
            Err(e) => return refuse(e),
        };
    let spawn = state.spawn.current();
    let Some(spawn) = spawn.filter(|s| s.id == claims.resource) else {
        return (StatusCode::GONE, "spawn channel stopped").into_response();
    };
    with_protocol(upgrade, subprotocol)
        .max_message_size(16 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            serve_peer(socket, &spawn.hub, &spawn.stop).await;
        })
}

#[cfg(test)]
mod tests {
    use super::super::listeners::testing::{free_ports, is_free};
    use super::*;

    #[test]
    fn forward_hosts_are_limited() {
        assert!(allowed_forward_host("127.0.0.1"));
        assert!(allowed_forward_host("localhost"));
        assert!(allowed_forward_host("::1"));
        assert!(!allowed_forward_host("8.8.8.8"));
        assert!(!allowed_forward_host("example.com"));
    }

    #[test]
    fn bypass_rules() {
        let rules = vec!["10.0.0.0/8".to_owned(), ".corp.example".to_owned()];
        assert!(bypass_matches(&rules, "10.1.2.3"));
        assert!(!bypass_matches(&rules, "11.1.2.3"));
        assert!(bypass_matches(&rules, "git.corp.example"));
        assert!(bypass_matches(&rules, "corp.example"));
        assert!(!bypass_matches(&rules, "notcorp.example"));
    }

    fn service() -> (ServerContext, TunnelServiceImpl) {
        let ctx = ServerContext::new(Default::default(), Some("old".into()));
        let service = TunnelServiceImpl::new(TunnelState::new(ctx.clone()));
        (ctx, service)
    }

    /// A call from the host that runs the Space.
    fn from_host<T>(body: T) -> Request<T> {
        let mut request = Request::new(body);
        request
            .extensions_mut()
            .insert(crate::auth::CallerIdentity {
                token_verified: true,
                ..Default::default()
            });
        request
    }

    /// A connected client of a forward to a guest server that does `serve`.
    async fn spliced<F, Fut>(
        serve: F,
    ) -> (
        Arc<Forward>,
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        tokio::task::JoinHandle<Fut::Output>,
    )
    where
        F: FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
        Fut: std::future::Future + Send + 'static,
        Fut::Output: Send + 'static,
    {
        let guest = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = guest.local_addr().unwrap().port();
        let served = tokio::spawn(async move { serve(guest.accept().await.unwrap().0).await });
        let forward = Arc::new(Forward {
            id: "f".into(),
            host: "127.0.0.1".into(),
            port,
            expires_at: SystemTime::now(),
            active: AtomicU32::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            closed: CancellationToken::new(),
        });
        let state = forward.clone();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |upgrade: WebSocketUpgrade| async move {
                let target = tokio::net::TcpStream::connect((state.host.as_str(), state.port))
                    .await
                    .unwrap();
                upgrade.on_upgrade(move |socket| splice_tcp(socket, target, state))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        (forward, ws, served)
    }

    async fn becomes_idle(forward: &Forward, within: Duration) {
        tokio::time::timeout(within, async {
            while forward.active.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the connection ended with its client");
    }

    /// A guest server that keeps its end open after the client left (a
    /// database, a chat server) must not keep the forward in use: it would
    /// never be collected.
    #[tokio::test]
    async fn a_quiet_target_does_not_outlive_its_client() {
        use tokio_tungstenite::tungstenite::Message as Ws;
        let (forward, mut ws, served) = spliced(|target| async move {
            tokio::time::sleep(Duration::from_secs(600)).await;
            drop(target);
        })
        .await;
        ws.send(Ws::Binary(b"hi".to_vec())).await.unwrap();
        while forward.bytes_in.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(forward.active.load(Ordering::SeqCst), 1);
        ws.close(None).await.unwrap();
        drop(ws);
        becomes_idle(&forward, TARGET_LINGER + Duration::from_secs(5)).await;
        served.abort();
    }

    /// The target's end of output does not cut off what the client had sent.
    #[tokio::test]
    async fn a_target_that_is_done_sending_still_gets_its_input() {
        use tokio_tungstenite::tungstenite::Message as Ws;
        const SENT: usize = 4 * 1024 * 1024;
        let (forward, mut ws, served) = spliced(|mut target| async move {
            target.shutdown().await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut got = Vec::new();
            target.read_to_end(&mut got).await.unwrap();
            got.len()
        })
        .await;
        for _ in 0..SENT / 65536 {
            ws.feed(Ws::Binary(vec![7; 65536])).await.unwrap();
        }
        ws.close(None).await.unwrap();
        assert_eq!(served.await.unwrap(), SENT);
        becomes_idle(&forward, Duration::from_secs(5)).await;
    }

    async fn becomes_free(port: u16) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !is_free(port).await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the listener closed in time");
    }

    async fn host_ports(s: &TunnelServiceImpl, ports: &[u32]) -> StartHostPortsResponse {
        s.start_host_ports(from_host(StartHostPortsRequest {
            ports: ports.to_vec(),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner()
    }

    async fn hotspot(s: &TunnelServiceImpl, port: u16) -> StartHotspotResponse {
        s.start_hotspot(from_host(StartHotspotRequest {
            socks_port: port.into(),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner()
    }

    async fn exit(s: &TunnelServiceImpl, port: u16) {
        s.start_exit(from_host(StartExitRequest {
            socks_port: port.into(),
        }))
        .await
        .unwrap();
    }

    fn slot_spec(slot: u16) -> crate::services::share_slots::SlotSpec {
        crate::services::share_slots::SlotSpec {
            slot,
            port: 9,
            allow: vec![],
            expect_hosts: vec![],
            ttl: Duration::from_secs(60),
            max_bytes: 0,
        }
    }

    #[tokio::test]
    async fn host_ports_restart_on_the_same_ports_at_once() {
        let (_ctx, s) = service();
        let ports = free_ports::<3>().await;
        let wanted = ports.map(u32::from);
        for _ in 0..50 {
            let r = host_ports(&s, &wanted).await;
            assert_eq!(r.listening, wanted);
            assert!(r.skipped.is_empty(), "{:?}", r.skipped);
        }
        s.stop_host_ports(from_host(StopHostPortsRequest {}))
            .await
            .unwrap();
        // A stop returns with the ports free.
        for port in ports {
            assert!(is_free(port).await);
        }
        assert_eq!(host_ports(&s, &wanted).await.listening, wanted);
        // A revocation does not wait; the next start does.
        s.state.revoke_all();
        assert_eq!(host_ports(&s, &wanted).await.listening, wanted);
    }

    #[tokio::test]
    async fn the_hotspot_and_the_exit_restart_on_the_same_port_at_once() {
        let (_ctx, s) = service();
        let [socks, out] = free_ports().await;
        let mut last = hotspot(&s, socks).await;
        for _ in 0..50 {
            last = hotspot(&s, socks).await;
        }
        s.stop_hotspot(from_host(StopHotspotRequest {
            hotspot_id: last.hotspot_id,
        }))
        .await
        .unwrap();
        assert!(is_free(socks).await);
        for _ in 0..50 {
            exit(&s, out).await;
            s.stop_exit(from_host(StopExitRequest {})).await.unwrap();
            assert!(is_free(out).await);
        }
        hotspot(&s, socks).await;
        exit(&s, out).await;
        s.state.revoke_all();
        hotspot(&s, socks).await;
        exit(&s, out).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_starts_and_stops_take_turns() {
        let (_ctx, s) = service();
        let [port] = free_ports().await;
        let mut all = tokio::task::JoinSet::new();
        for i in 0..48 {
            let s = s.clone();
            all.spawn(async move {
                if i % 3 == 0 {
                    s.stop_host_ports(from_host(StopHostPortsRequest {}))
                        .await
                        .unwrap();
                } else {
                    let r = host_ports(&s, &[port.into()]).await;
                    assert!(r.skipped.is_empty(), "{:?}", r.skipped);
                }
            });
        }
        while let Some(done) = all.join_next().await {
            done.unwrap();
        }
        assert_eq!(
            host_ports(&s, &[port.into()]).await.listening,
            [u32::from(port)]
        );
    }

    #[tokio::test]
    async fn repeated_host_ports_are_published_once_in_order() {
        let (_ctx, s) = service();
        let [a, b] = free_ports().await.map(u32::from);
        let r = host_ports(&s, &[b, a, b, 70_000, a, 70_000]).await;
        assert_eq!(r.listening, [b, a]);
        assert_eq!(r.skipped.len(), 1, "{:?}", r.skipped);
        assert_eq!(r.skipped[0].port, 70_000);
    }

    /// Installs a spawn channel with its files in `dir`; returns its port.
    async fn install_spawn(
        s: &TunnelServiceImpl,
        id: &str,
        dir: &std::path::Path,
    ) -> (u16, super::super::spawn::SpawnFiles) {
        let (hub, stop) = (Hub::new(), CancellationToken::new());
        let hold = s.state.spawn.listeners.hold();
        let listener = hold.bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let files = super::super::spawn::SpawnFiles::write(dir, "capability", "address").unwrap();
        {
            let (hub, stop) = (hub.clone(), stop.clone());
            hold.spawn(async move {
                tokio::select! {
                    _ = cua_spacesd_socks::serve_forward(listener, hub, SPAWN_PEER_HOST.into(), 0) => {}
                    _ = stop.cancelled() => {}
                }
            });
        }
        *s.state.spawn.session.lock().unwrap() = Some(Arc::new(Spawn {
            id: id.into(),
            address: String::new(),
            hub,
            stop,
            files: files.clone(),
        }));
        (port, files)
    }

    /// Installs a hotspot with `id` on `port` without taking `turn`.
    async fn install_hotspot(s: &TunnelServiceImpl, id: &str, port: u16, set_system_proxy: bool) {
        let (hub, stop) = (Hub::new(), CancellationToken::new());
        let hold = s.state.hotspot.listeners.hold();
        let listener = hold.bind(("127.0.0.1", port)).await.unwrap();
        let socks_address = listener.local_addr().unwrap();
        {
            let (hub, stop) = (hub.clone(), stop.clone());
            let policy: cua_spacesd_socks::Policy = Arc::new(|_, _| Route::Peer);
            hold.spawn(async move {
                tokio::select! {
                    _ = cua_spacesd_socks::serve_socks(listener, hub, policy) => {}
                    _ = stop.cancelled() => {}
                }
            });
        }
        *s.state.hotspot.session.lock().unwrap() = Some(Arc::new(Hotspot {
            id: id.into(),
            socks_address,
            hub,
            peer_principal: Mutex::new(String::new()),
            attached: Arc::default(),
            stop,
            set_system_proxy,
        }));
    }

    #[tokio::test]
    async fn a_stopped_spawn_channel_frees_its_port() {
        let (_ctx, s) = service();
        let dir = tempfile::tempdir().unwrap();
        let (port, files) = install_spawn(&s, "sp-1", dir.path()).await;
        let revocation = s.state.revocation();
        // Another id's stop leaves it (and does not wait for it).
        assert!(!s.state.stop_spawn(Some("sp-2"), revocation).await.unwrap());
        assert!(!is_free(port).await);
        assert!(s.state.stop_spawn(Some("sp-1"), revocation).await.unwrap());
        assert!(is_free(port).await);
        assert!(!files.token.exists() && !files.address.exists());
    }

    #[tokio::test]
    async fn revoke_all_closes_the_share_slots_and_every_listener() {
        let (_ctx, s) = service();
        let [slot, port, socks, out] = free_ports().await;
        s.state.slots.publish(slot_spec(slot)).await.unwrap();
        host_ports(&s, &[port.into()]).await;
        hotspot(&s, socks).await;
        exit(&s, out).await;
        s.state.revoke_all();
        assert!(s.state.slots.served().is_empty());
        assert!(s.state.host_ports.current().is_none());
        assert!(s.state.hotspot.current().is_none());
        assert!(s.state.exit.current().is_none());
        for port in [slot, port, socks, out] {
            becomes_free(port).await;
        }
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", slot))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_rotated_or_emptied_token_file_closes_the_share_slots() {
        let (ctx, s) = service();
        let [slot] = free_ports().await;
        for token in [Some("new"), None] {
            s.state.slots.publish(slot_spec(slot)).await.unwrap();
            let c = tokio::net::TcpStream::connect(("127.0.0.1", slot)).await;
            assert!(c.is_ok());
            drop(c);
            assert!(ctx.apply_file_token(token));
            becomes_free(slot).await;
            assert!(s.state.slots.served().is_empty());
            assert!(tokio::net::TcpStream::connect(("127.0.0.1", slot))
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn a_start_under_way_does_not_outlive_a_revocation() {
        let (_ctx, s) = service();
        let [port, socks, out] = free_ports().await;
        let turns = (
            s.state.host_ports.turn.lock().await,
            s.state.hotspot.turn.lock().await,
            s.state.exit.turn.lock().await,
        );
        let mut ports = s.start_host_ports(from_host(StartHostPortsRequest {
            ports: vec![port.into()],
            ..Default::default()
        }));
        let mut spot = s.start_hotspot(from_host(StartHotspotRequest {
            socks_port: socks.into(),
            set_system_proxy: true,
            ..Default::default()
        }));
        let mut way_out = s.start_exit(from_host(StartExitRequest {
            socks_port: out.into(),
        }));
        assert!(futures_util::poll!(&mut ports).is_pending());
        assert!(futures_util::poll!(&mut spot).is_pending());
        assert!(futures_util::poll!(&mut way_out).is_pending());
        s.state.revoke_all();
        drop(turns);
        assert_eq!(ports.await.unwrap_err().code(), Code::Aborted);
        assert_eq!(spot.await.unwrap_err().code(), Code::Aborted);
        assert_eq!(way_out.await.unwrap_err().code(), Code::Aborted);
        for port in [port, socks, out] {
            assert!(is_free(port).await);
        }
        s.state
            .ctx
            .update_init(|state| assert!(state.proxy_env.is_empty()));
    }

    #[tokio::test]
    async fn a_revoked_start_leaves_the_next_owners_sessions() {
        let (_ctx, s) = service();
        let [port, socks, out] = free_ports().await;
        let turns = (
            s.state.host_ports.turn.lock().await,
            s.state.hotspot.turn.lock().await,
            s.state.exit.turn.lock().await,
            s.state.spawn.turn.lock().await,
        );
        let mut ports = s.start_host_ports(from_host(StartHostPortsRequest::default()));
        let mut spot = s.start_hotspot(from_host(StartHotspotRequest {
            socks_port: socks.into(),
            ..Default::default()
        }));
        let mut way_out = s.start_exit(from_host(StartExitRequest::default()));
        let mut spawn = s.start_spawn(from_host(StartSpawnRequest {
            capability: "revoked".into(),
            ..Default::default()
        }));
        assert!(futures_util::poll!(&mut ports).is_pending());
        assert!(futures_util::poll!(&mut spot).is_pending());
        assert!(futures_util::poll!(&mut way_out).is_pending());
        assert!(futures_util::poll!(&mut spawn).is_pending());
        s.state.revoke_all();
        // The next owner's starts get in first. This test holds the turns,
        // so they run on another service and their sessions are moved in.
        let (_next_ctx, next) = service();
        let new_ports = host_ports(&next, &[port.into()]).await.session_id;
        let new_spot = hotspot(&next, socks).await.hotspot_id;
        exit(&next, out).await;
        *s.state.host_ports.session.lock().unwrap() = next.state.host_ports.current();
        *s.state.hotspot.session.lock().unwrap() = next.state.hotspot.current();
        *s.state.exit.session.lock().unwrap() = next.state.exit.current();
        let dir = tempfile::tempdir().unwrap();
        let (spawn_port, files) = install_spawn(&s, "sp-next", dir.path()).await;
        drop(turns);
        assert_eq!(ports.await.unwrap_err().code(), Code::Aborted);
        assert_eq!(spot.await.unwrap_err().code(), Code::Aborted);
        // Not the address of the next owner's exit either.
        assert_eq!(way_out.await.unwrap_err().code(), Code::Aborted);
        assert_eq!(spawn.await.unwrap_err().code(), Code::Aborted);
        assert_eq!(s.state.host_ports.current().unwrap().id, new_ports);
        assert_eq!(s.state.hotspot.current().unwrap().id, new_spot);
        assert_eq!(s.state.exit.current().unwrap().socks_address.port(), out);
        assert_eq!(s.state.spawn.current().unwrap().id, "sp-next");
        assert!(files.token.exists() && files.address.exists());
        // Long enough for a cancelled listener to close.
        tokio::time::sleep(Duration::from_millis(100)).await;
        for port in [port, socks, out, spawn_port] {
            assert!(!is_free(port).await);
        }
    }

    #[tokio::test]
    async fn a_revoked_stop_or_unpublish_leaves_the_next_owners_sessions() {
        let (_ctx, s) = service();
        let [port, socks, out, slot] = free_ports().await;
        let turns = (
            s.state.host_ports.turn.lock().await,
            s.state.hotspot.turn.lock().await,
            s.state.exit.turn.lock().await,
            s.state.spawn.turn.lock().await,
            s.state.slots.lock_turn().await,
        );
        let mut stop_ports = s.stop_host_ports(from_host(StopHostPortsRequest {}));
        let mut stop_way_out = s.stop_exit(from_host(StopExitRequest {}));
        let mut stop_spawn_any = s.stop_spawn(from_host(StopSpawnRequest::default()));
        let mut stop_spawn_old = s.stop_spawn(from_host(StopSpawnRequest {
            spawn_id: "sp-old".into(),
        }));
        let mut stop_spawn_next = s.stop_spawn(from_host(StopSpawnRequest {
            spawn_id: "sp-next".into(),
        }));
        let mut stop_spot_old = s.stop_hotspot(from_host(StopHotspotRequest {
            hotspot_id: "hs-old".into(),
        }));
        let mut stop_spot_next = s.stop_hotspot(from_host(StopHotspotRequest {
            hotspot_id: "hs-next".into(),
        }));
        let mut unpublish =
            s.unpublish_share_slot(from_host(UnpublishShareSlotRequest { slot: slot.into() }));
        assert!(futures_util::poll!(&mut stop_ports).is_pending());
        assert!(futures_util::poll!(&mut stop_way_out).is_pending());
        assert!(futures_util::poll!(&mut stop_spawn_any).is_pending());
        assert!(futures_util::poll!(&mut stop_spawn_old).is_pending());
        assert!(futures_util::poll!(&mut stop_spawn_next).is_pending());
        assert!(futures_util::poll!(&mut stop_spot_old).is_pending());
        assert!(futures_util::poll!(&mut stop_spot_next).is_pending());
        assert!(futures_util::poll!(&mut unpublish).is_pending());
        s.state.revoke_all();
        // The next owner's sessions are installed while the test holds `turn`.
        let (_next_ctx, next) = service();
        let new_ports = host_ports(&next, &[port.into()]).await.session_id;
        exit(&next, out).await;
        next.state.slots.publish(slot_spec(slot)).await.unwrap();
        *s.state.host_ports.session.lock().unwrap() = next.state.host_ports.current();
        *s.state.exit.session.lock().unwrap() = next.state.exit.current();
        install_hotspot(&s, "hs-next", socks, true).await;
        let dir = tempfile::tempdir().unwrap();
        let (spawn_port, files) = install_spawn(&s, "sp-next", dir.path()).await;
        s.state.slots.move_slot_from(slot, &next.state.slots);
        s.state.ctx.update_init(|state| {
            state
                .proxy_env
                .insert("ALL_PROXY".into(), format!("socks5h://127.0.0.1:{socks}"));
            state
                .spawn_env
                .insert(super::super::spawn::ENV_SPACE.into(), "next".into());
        });
        drop(turns);
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(stop_ports.await.unwrap_err().code(), Code::Aborted);
            assert_eq!(stop_way_out.await.unwrap_err().code(), Code::Aborted);
            assert_eq!(stop_spawn_any.await.unwrap_err().code(), Code::Aborted);
            assert_eq!(stop_spawn_old.await.unwrap_err().code(), Code::Aborted);
            assert_eq!(stop_spawn_next.await.unwrap_err().code(), Code::Aborted);
            assert_eq!(stop_spot_old.await.unwrap_err().code(), Code::Aborted);
            assert_eq!(stop_spot_next.await.unwrap_err().code(), Code::Aborted);
            assert_eq!(unpublish.await.unwrap_err().code(), Code::Aborted);
        })
        .await
        .expect("revoked stops returned in time");
        assert_eq!(s.state.host_ports.current().unwrap().id, new_ports);
        assert_eq!(s.state.hotspot.current().unwrap().id, "hs-next");
        assert_eq!(s.state.exit.current().unwrap().socks_address.port(), out);
        assert_eq!(s.state.spawn.current().unwrap().id, "sp-next");
        assert_eq!(s.state.slots.served().len(), 1);
        assert!(files.token.exists() && files.address.exists());
        s.state.ctx.update_init(|state| {
            assert!(state.proxy_env.contains_key("ALL_PROXY"));
            assert_eq!(
                state
                    .spawn_env
                    .get(super::super::spawn::ENV_SPACE)
                    .map(String::as_str),
                Some("next")
            );
        });
        // Long enough for any cancelled listener to close.
        tokio::time::sleep(Duration::from_millis(100)).await;
        for port in [port, socks, out, spawn_port, slot] {
            assert!(!is_free(port).await);
        }
        // A fresh call after revocation still succeeds.
        s.unpublish_share_slot(from_host(UnpublishShareSlotRequest { slot: slot.into() }))
            .await
            .unwrap();
        assert!(s.state.slots.served().is_empty());
        assert!(is_free(slot).await);
    }

    #[tokio::test]
    async fn a_session_revocation_rejects_queued_stops_before_the_watcher_runs() {
        use std::task::Poll;
        let (ctx, s) = service();
        let [port, socks, out, slot] = free_ports().await;
        let new_ports = host_ports(&s, &[port.into()]).await.session_id;
        let new_spot = hotspot(&s, socks).await.hotspot_id;
        exit(&s, out).await;
        let dir = tempfile::tempdir().unwrap();
        let (spawn_port, files) = install_spawn(&s, "sp-1", dir.path()).await;
        s.state.slots.publish(slot_spec(slot)).await.unwrap();
        let turns = (
            s.state.host_ports.turn.lock().await,
            s.state.hotspot.turn.lock().await,
            s.state.exit.turn.lock().await,
            s.state.spawn.turn.lock().await,
            s.state.slots.lock_turn().await,
        );
        let mut stop_ports = s.stop_host_ports(from_host(StopHostPortsRequest {}));
        let mut stop_spot = s.stop_hotspot(from_host(StopHotspotRequest {
            hotspot_id: new_spot.clone(),
        }));
        let mut stop_way_out = s.stop_exit(from_host(StopExitRequest {}));
        let mut stop_spawn = s.stop_spawn(from_host(StopSpawnRequest::default()));
        let mut unpublish =
            s.unpublish_share_slot(from_host(UnpublishShareSlotRequest { slot: slot.into() }));
        assert!(futures_util::poll!(&mut stop_ports).is_pending());
        assert!(futures_util::poll!(&mut stop_spot).is_pending());
        assert!(futures_util::poll!(&mut stop_way_out).is_pending());
        assert!(futures_util::poll!(&mut stop_spawn).is_pending());
        assert!(futures_util::poll!(&mut unpublish).is_pending());
        // Revoke without yielding so the watcher has not called `revoke_all`.
        ctx.revoke_sessions_keep_connections();
        drop(turns);
        fn aborted<T>(poll: Poll<Result<T, Status>>) -> Code {
            match poll {
                Poll::Ready(Err(err)) => err.code(),
                Poll::Ready(Ok(_)) => panic!("expected Aborted, got Ok"),
                Poll::Pending => panic!("expected immediate Aborted"),
            }
        }
        assert_eq!(aborted(futures_util::poll!(&mut stop_ports)), Code::Aborted);
        assert_eq!(aborted(futures_util::poll!(&mut stop_spot)), Code::Aborted);
        assert_eq!(
            aborted(futures_util::poll!(&mut stop_way_out)),
            Code::Aborted
        );
        assert_eq!(aborted(futures_util::poll!(&mut stop_spawn)), Code::Aborted);
        assert_eq!(aborted(futures_util::poll!(&mut unpublish)), Code::Aborted);
        // None of the rejected stops mutated state before the watcher ran.
        assert_eq!(s.state.host_ports.current().unwrap().id, new_ports);
        assert_eq!(s.state.hotspot.current().unwrap().id, new_spot);
        assert_eq!(s.state.exit.current().unwrap().socks_address.port(), out);
        assert_eq!(s.state.spawn.current().unwrap().id, "sp-1");
        assert!(files.token.exists() && files.address.exists());
        assert_eq!(s.state.slots.served().len(), 1);
        for port in [port, socks, out, spawn_port, slot] {
            becomes_free(port).await;
        }
    }

    #[test]
    fn a_revoked_publish_is_aborted() {
        use std::io::{Error, ErrorKind};
        let code = |kind| publish_failed(26500, &Error::from(kind)).code();
        assert_eq!(code(ErrorKind::ConnectionAborted), Code::Aborted);
        assert_eq!(code(ErrorKind::AddrInUse), Code::Unavailable);
    }

    #[test]
    fn a_revoked_unpublish_is_aborted() {
        use std::io::{Error, ErrorKind};
        let code = |kind| unpublish_failed(26500, &Error::from(kind)).code();
        assert_eq!(code(ErrorKind::ConnectionAborted), Code::Aborted);
        assert_eq!(code(ErrorKind::Other), Code::Unavailable);
    }

    type Client = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    /// Serves the peer sockets of `state`.
    async fn sockets(state: TunnelState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let app = axum::Router::new()
            .route(
                cua_proto::metadata::HOST_PORTS_WS_PATH,
                axum::routing::get(host_ports_ws),
            )
            .route(
                cua_proto::metadata::HOTSPOT_WS_PATH,
                axum::routing::get(hotspot_ws),
            )
            .with_state(state);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        at
    }

    /// Opens a peer socket, or the status it was refused with.
    async fn attach(at: SocketAddr, path: &str) -> Result<Client, u16> {
        let tcp = tokio::net::TcpStream::connect(at).await.unwrap();
        match tokio_tungstenite::client_async(format!("ws://{at}{path}"), tcp).await {
            Ok((ws, _)) => Ok(ws),
            Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
            Err(e) => panic!("{e}"),
        }
    }

    async fn connected(hub: &Hub) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !hub.is_connected() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("attached in time");
    }

    #[tokio::test]
    async fn host_ports_take_one_peer_and_stop_when_it_leaves() {
        let (_ctx, s) = service();
        let at = sockets(s.state.clone()).await;
        let [port] = free_ports().await;
        let r = host_ports(&s, &[port.into()]).await;
        // Two sockets that open together: one is refused.
        let (a, b) = tokio::join!(attach(at, &r.ws_path), attach(at, &r.ws_path));
        let (peer, refused) = match (a, b) {
            (Ok(peer), Err(code)) | (Err(code), Ok(peer)) => (peer, code),
            (a, b) => panic!("one peer: {} {}", a.is_ok(), b.is_ok()),
        };
        assert_eq!(refused, 409);
        connected(&s.state.host_ports.current().unwrap().hub).await;
        assert_eq!(attach(at, &r.ws_path).await.err(), Some(409));
        // The refused socket left the session alone.
        assert!(!is_free(port).await);
        // Gone without a close frame, as when the host's process dies.
        drop(peer);
        becomes_free(port).await;
        assert!(s.state.host_ports.current().is_none());
        assert_eq!(attach(at, &r.ws_path).await.err(), Some(410));
    }

    #[tokio::test]
    async fn a_stale_host_ports_socket_leaves_the_newer_session() {
        let (_ctx, s) = service();
        let at = sockets(s.state.clone()).await;
        let [port] = free_ports().await;
        let old = host_ports(&s, &[port.into()]).await;
        let mut stale = attach(at, &old.ws_path).await.unwrap();
        let old_session = s.state.host_ports.current().unwrap();
        connected(&old_session.hub).await;
        let new = host_ports(&s, &[port.into()]).await;
        assert_eq!(new.listening, [u32::from(port)]);
        // The old socket ends, and its teardown runs to the end (the claim
        // is released last).
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(_)) = stale.next().await {}
            while old_session.attached.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the old socket ended");
        assert_eq!(s.state.host_ports.current().unwrap().id, new.session_id);
        assert!(!is_free(port).await);
        assert!(!s
            .state
            .stop_host_ports(Some(&old.session_id), s.state.revocation())
            .await
            .unwrap());
        assert!(attach(at, &new.ws_path).await.is_ok());
    }

    #[tokio::test]
    async fn a_revocation_ends_the_connections_a_peer_carries() {
        let (_ctx, s) = service();
        let at = sockets(s.state.clone()).await;
        let [port] = free_ports().await;
        let r = host_ports(&s, &[port.into()]).await;
        let mut peer = attach(at, &r.ws_path).await.unwrap();
        connected(&s.state.host_ports.current().unwrap().hub).await;
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        // The connection reaches the peer, which never answers.
        assert!(peer.next().await.unwrap().unwrap().is_binary());
        s.state.revoke_all();
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(c.read(&mut [0u8; 1]).await.unwrap_or(0), 0);
            while let Some(Ok(_)) = peer.next().await {}
        })
        .await
        .expect("both ends closed in time");
    }

    #[tokio::test]
    async fn a_revocation_ends_a_peer_held_by_a_client_that_does_not_read() {
        use cua_spacesd_socks::Frame;
        let (_ctx, s) = service();
        let at = sockets(s.state.clone()).await;
        let [port] = free_ports().await;
        let r = host_ports(&s, &[port.into()]).await;
        let mut peer = attach(at, &r.ws_path).await.unwrap();
        let session = s.state.host_ports.current().unwrap();
        connected(&session.hub).await;
        let mut clients = Vec::new();
        let mut streams = Vec::new();
        for _ in 0..2 {
            clients.push(
                tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap(),
            );
            let open = peer.next().await.unwrap().unwrap().into_data();
            let Ok(Frame::Open { stream, .. }) = Frame::decode(&open) else {
                panic!("not an open");
            };
            let ok = Frame::OpenOk { stream }.encode();
            peer.send(ok.into()).await.unwrap();
            streams.push(stream);
        }
        // The first client never reads: its frames fill every buffer on the
        // way until the hub waits for it and takes nothing more.
        let data = Frame::Data {
            stream: streams[0],
            bytes: vec![0; 256 * 1024],
        }
        .encode();
        tokio::time::timeout(Duration::from_secs(60), async {
            while let Ok(sent) =
                tokio::time::timeout(Duration::from_secs(1), peer.send(data.clone().into())).await
            {
                sent.unwrap();
            }
        })
        .await
        .expect("the hub stalled in time");
        assert!(session.hub.is_connected());
        s.state.revoke_all();
        // The other client and the peer socket end after the grace.
        tokio::time::timeout(PEER_END_GRACE + Duration::from_secs(5), async {
            assert_eq!(clients[1].read(&mut [0u8; 1]).await.unwrap_or(0), 0);
            while let Some(Ok(_)) = peer.next().await {}
        })
        .await
        .expect("both ends closed in time");
        assert!(!session.hub.is_connected());
    }

    #[tokio::test]
    async fn the_hotspot_takes_one_peer_and_stops_when_it_leaves() {
        let (_ctx, s) = service();
        let at = sockets(s.state.clone()).await;
        let [port] = free_ports().await;
        let r = hotspot(&s, port).await;
        let peer = attach(at, &r.ws_path).await.unwrap();
        assert_eq!(attach(at, &r.ws_path).await.err(), Some(409));
        drop(peer);
        becomes_free(port).await;
        assert!(s.state.hotspot.current().is_none());
    }
}
