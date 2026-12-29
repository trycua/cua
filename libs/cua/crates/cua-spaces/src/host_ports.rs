//! The host's ports at `localhost` inside a Space.
//!
//! The `localhost` network preset opens ports of the computer that runs the
//! Space (`localhost:3000`). They are reachable at the name `host` on every
//! runtime ([`crate::topology::HOST_NAME`]). Where the Space's daemon can
//! ([`FEATURE`]), they also answer at `localhost:3000` inside the Space, so
//! an app written for a local dev server works unchanged:
//!
//! - the guest listens on `127.0.0.1:<port>` for each listed port, and
//!   relays each connection over a ticketed WebSocket to this process;
//! - this process connects it to the same port on this computer's own
//!   loopback, which also works for a host app bound to loopback only;
//! - nothing else is ever dialed: only the listed ports, never the Docker
//!   API or another local service, and `localhost:all` publishes nothing
//!   (it stays reachable at `host:<port>` with its warning). This process
//!   decides that from the ports it asked for; what the guest says it
//!   listens on can only narrow them.
//!
//! A port something in the Space already listens on is skipped; that port
//! stays reachable at `host:<port>`, and `cua network show` says so. It is
//! tried again once no connection is open through the session (publishing
//! again replaces the session, which would cut them).
//!
//! A container whose tree has members it can't reach by a route (VMs, and
//! members on other computers) gets one more port in the same session: the
//! tree proxy ([`crate::tree_proxy`]), a SOCKS5 server this process runs
//! for it, never a connection to anything on this computer. While it is
//! published, a listed port of the same number is at `host:<port>` only.

use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite;

use crate::error::{Error, Result};
use crate::hotspot::ExitStream;
use crate::space::Space;
use cua_spacesd_client::pb;

/// The capability a guest that publishes host ports advertises.
pub const FEATURE: &str = crate::topology::HOST_PORTS_FEATURE;

/// How long a guest may take to answer `StartHostPorts`, and again to
/// accept the host's socket.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a guest may take to answer `StopHostPorts`.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a listed port that has the tree proxy's number is not at `localhost`.
const TAKEN_BY_TREE_PROXY: &str = "the tree proxy answers there";

/// What one Space's published host ports look like now.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct HostPortsStatus {
    /// Answering at `localhost:<port>` inside the Space.
    pub at_localhost: Vec<u16>,
    /// Reachable at `host:<port>` only, with why.
    pub at_host_only: Vec<(u16, String)>,
    /// The tree proxy answers at `127.0.0.1:41920` inside the Space
    /// ([`crate::tree_proxy`]).
    pub tree_proxy: bool,
}

/// A published session: what the guest took, and the task that serves it.
struct Session {
    status: HostPortsStatus,
    /// Why the guest skipped the tree proxy's port.
    proxy_skipped: Option<String>,
    /// Every requested port is listening in the guest.
    complete: bool,
    /// Held by the serving task and by each connection open through it.
    open: Weak<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Session {
    /// Whether a connection is open through this session.
    fn in_use(&self) -> bool {
        self.open.strong_count() > 1
    }
}

/// One Space's session.
pub(crate) struct HostPortsRun {
    /// What was asked for; empty once the session is closed here and only
    /// the guest is left to stop.
    ports: Vec<u16>,
    /// Whether [`crate::tree_proxy::PORT`] is the tree proxy.
    proxy: bool,
    session: Session,
}

impl HostPortsRun {
    /// Whether this session still serves `ports` as asked. One that is
    /// missing ports is replaced, but not while a connection is open:
    /// replacing it would cut the ports that work.
    fn keeps(&self, ports: &[u16], proxy: bool) -> bool {
        self.ports == ports
            && self.proxy == proxy
            && !self.session.task.is_finished()
            && (self.session.complete || self.session.in_use())
    }

    /// Stops serving. The entry stays until the guest is stopped too, so a
    /// guest that does not answer now is asked again.
    fn close(&mut self) {
        self.session.task.abort();
        self.ports.clear();
        self.session.status = HostPortsStatus::default();
    }
}

impl Drop for HostPortsRun {
    fn drop(&mut self) {
        self.session.task.abort();
    }
}

/// What a guest's answer grants, bounded by what this process asked for.
#[derive(Debug, PartialEq, Eq)]
struct Grant {
    /// The ports the guest may open connections to.
    allowed: BTreeSet<u16>,
    status: HostPortsStatus,
    /// Why the guest skipped the tree proxy's port.
    proxy_skipped: Option<String>,
    complete: bool,
}

impl Grant {
    /// `resp` is the guest's word: a port outside `requested` is dropped,
    /// whichever list it is in. `proxy` says whether the tree proxy's port
    /// is the tree proxy, or a host port like any other.
    fn new(
        space: &str,
        requested: &BTreeSet<u16>,
        resp: &pb::StartHostPortsResponse,
        proxy: bool,
    ) -> Self {
        let known = |port: u32| u16::try_from(port).ok().filter(|p| requested.contains(p));
        let named = resp.listening.iter().copied();
        let named = named.chain(resp.skipped.iter().map(|s| s.port));
        // One line however many there are: the guest picks the number.
        let mut unknown = named.filter(|p| known(*p).is_none());
        if let Some(port) = unknown.next() {
            let more = unknown.count();
            tracing::warn!(
                space,
                port,
                more,
                "ignored host ports the Space was not given"
            );
        }
        let allowed: BTreeSet<u16> = resp.listening.iter().filter_map(|p| known(*p)).collect();
        let mut skipped: BTreeMap<u16, String> = resp
            .skipped
            .iter()
            .filter_map(|s| Some((known(s.port)?, s.reason.clone())))
            .filter(|(p, _)| !allowed.contains(p))
            .collect();
        let is_proxy = |p: u16| proxy && p == crate::tree_proxy::PORT;
        let proxy_skipped = proxy
            .then(|| skipped.remove(&crate::tree_proxy::PORT))
            .flatten();
        Self {
            status: HostPortsStatus {
                at_localhost: allowed.iter().copied().filter(|p| !is_proxy(*p)).collect(),
                at_host_only: skipped.into_iter().collect(),
                tree_proxy: allowed.iter().any(|p| is_proxy(*p)),
            },
            proxy_skipped,
            complete: allowed.len() == requested.len(),
            allowed,
        }
    }
}

/// Where a connection the guest opens goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    /// The tree proxy, served in memory.
    TreeProxy,
    /// This port on this computer's loopback.
    Loopback(u16),
}

/// The route of a connection to `host:port`, or `None` to refuse it. The
/// guest names its own loopback; this side only ever dials the same port on
/// this computer's.
fn route(allowed: &BTreeSet<u16>, proxy: bool, host: &str, port: u16) -> Option<Route> {
    if host != "127.0.0.1" || !allowed.contains(&port) {
        return None;
    }
    Some(if proxy && port == crate::tree_proxy::PORT {
        Route::TreeProxy
    } else {
        Route::Loopback(port)
    })
}

/// `ports` as a request: sorted, each once, without port 0.
fn requested(ports: &[u16]) -> BTreeSet<u16> {
    ports.iter().copied().filter(|p| *p != 0).collect()
}

/// A connection counted in [`Session::open`] while it lives.
struct Counted {
    io: ExitStream,
    _open: Arc<()>,
}

impl tokio::io::AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for Counted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// The sessions this process keeps, by Space.
///
/// `entries` is only ever locked for a lookup or a change in memory, never
/// while a Space is asked something: one that does not answer holds up
/// neither the others nor [`Self::status`]. What keeps two passes over the
/// same Space apart is its gate ([`Self::gate`]).
#[derive(Default)]
pub(crate) struct HostPortsTable {
    entries: Mutex<BTreeMap<String, HostPortsRun>>,
    /// One lock per Space with a pass running or waiting.
    gates: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl HostPortsTable {
    fn entries(&self) -> MutexGuard<'_, BTreeMap<String, HostPortsRun>> {
        self.entries.lock().expect("host ports")
    }

    /// The Spaces with a session, or with one still to stop in the guest.
    pub(crate) fn keys(&self) -> Vec<String> {
        self.entries().keys().cloned().collect()
    }

    /// What is published in Space `key` now.
    fn status(&self, key: &str) -> Option<HostPortsStatus> {
        self.entries()
            .get(key)
            .filter(|r| !r.ports.is_empty())
            .map(|r| r.session.status.clone())
    }

    fn keeps(&self, key: &str, ports: &[u16], proxy: bool) -> bool {
        self.entries()
            .get(key)
            .is_some_and(|r| r.keeps(ports, proxy))
    }

    /// Stops serving Space `key` ([`HostPortsRun::close`]). Whether it had
    /// an entry.
    fn close(&self, key: &str) -> bool {
        self.entries()
            .get_mut(key)
            .map(HostPortsRun::close)
            .is_some()
    }

    fn insert(&self, key: &str, run: HostPortsRun) {
        self.entries().insert(key.to_string(), run);
    }

    fn remove(&self, key: &str) {
        self.entries().remove(key);
    }

    /// Waits for Space `key`'s turn. What decides its host ports (settings,
    /// power, tree) is read after this, so a pass that waited acts on what
    /// holds now, not on what held when it arrived.
    async fn gate(&self, key: &str) -> HostPortsGate<'_> {
        let lock = self
            .gates
            .lock()
            .expect("host ports gates")
            .entry(key.to_string())
            .or_default()
            .clone();
        // Made before waiting, so a pass dropped while it waits cleans up.
        let mut gate = HostPortsGate {
            table: self,
            key: key.to_string(),
            lock: Some(lock.clone()),
            turn: None,
        };
        gate.turn = Some(lock.lock_owned().await);
        gate
    }
}

/// One Space's turn ([`HostPortsTable::gate`]), over when this is dropped.
/// The last one to go takes the Space's lock out of the table.
struct HostPortsGate<'a> {
    table: &'a HostPortsTable,
    key: String,
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
    turn: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for HostPortsGate<'_> {
    fn drop(&mut self) {
        // Clones are handed out under this lock, and whoever still has one
        // comes through here later, so a count of one is the table's own.
        let mut gates = self.table.gates.lock().expect("host ports gates");
        self.turn = None;
        self.lock = None;
        if gates
            .get(&self.key)
            .is_some_and(|l| Arc::strong_count(l) == 1)
        {
            gates.remove(&self.key);
        }
    }
}

/// The ports a Space's settings publish at `localhost` (the `localhost`
/// preset's listed ports; `all` publishes none).
pub fn published_ports(settings: &crate::network::NetworkSettings) -> Vec<u16> {
    if !settings.preset.opens_localhost() || settings.all_localhost_ports {
        return Vec::new();
    }
    let mut v = settings.localhost_ports.clone();
    v.sort_unstable();
    v.dedup();
    v
}

impl Space {
    /// Publishes `ports` of this computer's loopback at the same ports on
    /// this Space's loopback, until the returned task ends (or is aborted).
    /// With `proxy`, [`crate::tree_proxy::PORT`] among them is the tree
    /// proxy instead.
    pub async fn publish_host_ports(
        &self,
        ports: &[u16],
        proxy: Option<crate::Spaces>,
    ) -> Result<(HostPortsStatus, tokio::task::JoinHandle<()>)> {
        let session = self.start_host_ports(ports, proxy).await?;
        Ok((session.status, session.task))
    }

    async fn start_host_ports(
        &self,
        ports: &[u16],
        proxy: Option<crate::Spaces>,
    ) -> Result<Session> {
        self.require(FEATURE)?;
        let requested = requested(ports);
        let mut tunnel = self.spacesd()?.tunnel();
        let start = tunnel.start_host_ports(pb::StartHostPortsRequest {
            ports: requested.iter().map(|p| u32::from(*p)).collect(),
            ticket_ttl: None,
        });
        let session = async {
            let resp = tokio::time::timeout(SOCKET_TIMEOUT, start)
                .await
                .map_err(|_| Error::Stream("starting host ports: the Space did not answer".into()))?
                .map_err(cua_spacesd_client::Error::from)?
                .into_inner();
            self.serve_host_ports(&requested, &resp, proxy).await
        }
        .await;
        if session.is_err() {
            // The guest listens already, or may (an answer that came too
            // late or was lost); nobody would answer there.
            self.stop_host_ports_or_log().await;
        }
        session
    }

    /// Attaches this process to the session the guest started.
    async fn serve_host_ports(
        &self,
        requested: &BTreeSet<u16>,
        resp: &pb::StartHostPortsResponse,
        proxy: Option<crate::Spaces>,
    ) -> Result<Session> {
        let ws = self
            .open_websocket("host ports", &resp.ws_path, None)
            .await?;
        let (sink, stream) = ws.split();
        let sink = sink.with(|bytes: Vec<u8>| async move {
            Ok::<_, tungstenite::Error>(tungstenite::Message::Binary(bytes.into()))
        });
        let source = stream.filter_map(|m| async move {
            match m {
                Ok(tungstenite::Message::Binary(b)) => Some(b.to_vec()),
                _ => None,
            }
        });
        let id = self.id().to_string();
        let Grant {
            allowed,
            status,
            proxy_skipped,
            complete,
        } = Grant::new(&id, requested, resp, proxy.is_some());
        let allowed = Arc::new(allowed);
        let serving = Arc::new(());
        let open = Arc::downgrade(&serving);
        let proxy_for = id.clone();
        let task = tokio::spawn(async move {
            cua_hotspot::peer::serve_streams(
                Box::pin(source),
                Box::pin(sink),
                move |host: String, port: u16| {
                    let route = route(&allowed, proxy.is_some(), &host, port);
                    let proxy = proxy.clone();
                    let proxy_for = proxy_for.clone();
                    let open = serving.clone();
                    async move {
                        let io = match (route, proxy) {
                            (Some(Route::TreeProxy), Some(spaces)) => {
                                crate::tree_proxy::proxy_stream(spaces, proxy_for)
                            }
                            (Some(Route::Loopback(port)), _) => {
                                tokio::net::TcpStream::connect(("127.0.0.1", port))
                                    .await
                                    .map(crate::hotspot::boxed)?
                            }
                            _ => {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::PermissionDenied,
                                    format!(
                                        "{host}:{port} is not a host port this Space may reach"
                                    ),
                                ));
                            }
                        };
                        Ok(Counted { io, _open: open })
                    }
                },
            )
            .await;
            tracing::info!(space = %id, "host ports socket closed");
        });
        Ok(Session {
            status,
            proxy_skipped,
            complete,
            open,
            task,
        })
    }

    /// `TunnelService.StopHostPorts`: the guest closes its listeners.
    async fn stop_host_ports(&self) -> Result<()> {
        let mut tunnel = self.spacesd()?.tunnel();
        tokio::time::timeout(
            STOP_TIMEOUT,
            tunnel.stop_host_ports(pb::StopHostPortsRequest {}),
        )
        .await
        .map_err(|_| Error::Stream("stopping host ports: the Space did not answer".into()))?
        .map_err(cua_spacesd_client::Error::from)?;
        Ok(())
    }

    /// [`Self::stop_host_ports`] where a failure changes nothing.
    async fn stop_host_ports_or_log(&self) {
        if let Err(e) = self.stop_host_ports().await {
            tracing::debug!(space = %self.id(), error = %e, "stopping host ports");
        }
    }
}

impl crate::Spaces {
    /// Brings Space `key`'s published host ports in line with its settings
    /// (started, changed, re-attached after its daemon restarted, or
    /// stopped).
    pub async fn reconcile_host_ports(&self, key: &str) -> Result<()> {
        // Before anything is read: see [`HostPortsTable::gate`].
        let gate = self.inner.host_ports.gate(key).await;
        let settings = crate::network::settings_of(self.inner.registry.meta(key).as_ref());
        let ports = published_ports(&settings);
        let running = self.is_running(key);
        // A container that can't reach part of its tree by a route gets the
        // tree proxy on its loopback.
        let proxy = running && self.wants_tree_proxy(key, &settings).await;
        tracing::debug!(space = %key, running, proxy, ports = ?ports, "host ports reconcile");
        self.apply_host_ports_locked(&gate, running, &ports, proxy)
            .await
    }

    /// [`Self::apply_host_ports_locked`] with a turn of its own.
    #[cfg(test)]
    async fn apply_host_ports(
        &self,
        key: &str,
        running: bool,
        listed: &[u16],
        proxy: bool,
    ) -> Result<()> {
        let gate = self.inner.host_ports.gate(key).await;
        self.apply_host_ports_locked(&gate, running, listed, proxy)
            .await
    }

    /// Publishes `listed` (and the tree proxy, with `proxy`) in the Space
    /// whose turn `gate` is, or stops what is published there when neither
    /// is wanted.
    async fn apply_host_ports_locked(
        &self,
        gate: &HostPortsGate<'_>,
        running: bool,
        listed: &[u16],
        proxy: bool,
    ) -> Result<()> {
        let key = gate.key.as_str();
        let table = &self.inner.host_ports;
        let mut ports = requested(listed);
        let shadowed = proxy && !ports.insert(crate::tree_proxy::PORT);
        let ports: Vec<u16> = ports.into_iter().collect();
        if !running {
            table.remove(key);
            return Ok(());
        }
        if ports.is_empty() {
            if table.close(key) {
                let space = self.space(key).await?;
                if space.supports(FEATURE) {
                    space.stop_host_ports().await?;
                }
                table.remove(key);
            } else {
                // Perhaps published before this process started.
                let space = self.space(key).await?;
                if space.supports(FEATURE) {
                    space.stop_host_ports_or_log().await;
                }
            }
            return Ok(());
        }
        if table.keeps(key, &ports, proxy) {
            return Ok(());
        }
        let replaces = table.close(key);
        let space = self.space(key).await?;
        if !space.supports(FEATURE) {
            // Reachable at `host:<port>` only (the gateway or the runtime's
            // own name for the host); `network show` says so.
            table.remove(key);
            return Ok(());
        }
        if replaces {
            // First on its own, so the guest has let go of the old
            // listeners when it binds the same ports again.
            space.stop_host_ports_or_log().await;
        }
        let mut session = space
            .start_host_ports(&ports, proxy.then(|| self.clone()))
            .await?;
        if shadowed {
            // The proxy has the listed port, or neither does: something in
            // the Space holds it.
            let why = if session.status.tree_proxy {
                Some(TAKEN_BY_TREE_PROXY.into())
            } else {
                session.proxy_skipped.take()
            };
            let status = &mut session.status;
            status
                .at_host_only
                .extend(why.map(|w| (crate::tree_proxy::PORT, w)));
            status.at_host_only.sort();
        }
        table.insert(
            key,
            HostPortsRun {
                ports,
                proxy,
                session,
            },
        );
        Ok(())
    }

    /// Whether Space `key` is a container that gets the tree proxy: its tree
    /// has members it can't reach by a route ([`crate::tree_proxy::wanted`]).
    pub(crate) async fn wants_tree_proxy(
        &self,
        key: &str,
        settings: &crate::network::NetworkSettings,
    ) -> bool {
        let Ok(crate::SpaceId::Local { name }) = crate::SpaceId::parse(key) else {
            return false;
        };
        let tree = self.book_tree_of(key);
        let members = cua_vmm::tree::running_members(&tree);
        let linked = self.linked_trees().contains(&tree);
        if !crate::tree_proxy::wanted(settings, &members, linked) {
            return false;
        }
        match self.inner.sandboxes.connect(&name).await {
            Ok(sb) => {
                crate::network::backend_kind(sb.runtime_type())
                    == Some(cua_vmm::BackendKind::Container)
            }
            Err(_) => false,
        }
    }

    /// What Space `key`'s host ports look like now.
    pub async fn host_ports_status(&self, key: &str) -> Option<HostPortsStatus> {
        self.inner.host_ports.status(key)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::network::{NetworkPreset, NetworkSettings};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use cua_hotspot::Frame;
    use cua_proto::env::v1::stream_service_server::{StreamService, StreamServiceServer};
    use cua_proto::env::v1::system_service_server::{SystemService, SystemServiceServer};
    use cua_proto::env::v1::tunnel_service_server::{TunnelService, TunnelServiceServer};
    use cua_proto::env::v1::volume_service_server::{VolumeService, VolumeServiceServer};
    use cua_sandbox_core::{
        InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalState,
        LocalSummary, PowerControl, RuntimeResult, SandboxState,
    };
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;
    use tonic::{Request, Response, Status};

    const PROXY: u16 = crate::tree_proxy::PORT;

    #[test]
    fn only_listed_localhost_ports_are_published() {
        let mut s = NetworkSettings::preset(NetworkPreset::Localhost);
        s.localhost_ports = vec![5432, 3000, 3000];
        assert_eq!(published_ports(&s), vec![3000, 5432]);
        s.all_localhost_ports = true;
        s.localhost_ports.clear();
        assert!(
            published_ports(&s).is_empty(),
            "all ports: none at localhost"
        );
        assert!(published_ports(&NetworkSettings::internet()).is_empty());
    }

    fn answer(listening: &[u32], skipped: &[u32]) -> pb::StartHostPortsResponse {
        pb::StartHostPortsResponse {
            listening: listening.to_vec(),
            skipped: skipped
                .iter()
                .map(|p| pb::HostPortSkipped {
                    port: *p,
                    reason: "in use".into(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_request_is_sorted_once_each_and_never_port_0() {
        let r: Vec<u16> = requested(&[5432, 0, PROXY, 3000, PROXY, 3000])
            .into_iter()
            .collect();
        assert_eq!(r, [3000, 5432, PROXY]);
    }

    #[test]
    fn a_guest_answer_only_narrows_the_request() {
        let asked = requested(&[3000, 5432, 8080]);
        let g = Grant::new(
            "s",
            &asked,
            // Not asked for: 22, 0, out of range, and 3000 + 65536.
            &answer(
                &[8080, 3000, 3000, 22, 0, 70000, 68536],
                &[5432, 2375, 0, 3000],
            ),
            false,
        );
        assert_eq!(g.allowed, BTreeSet::from([3000, 8080]));
        assert_eq!(g.status.at_localhost, [3000, 8080]);
        assert_eq!(g.status.at_host_only, [(5432, "in use".to_string())]);
        assert!(!g.status.tree_proxy);
        assert!(!g.complete);
        for port in [22, 0, 5432, 2375, 4464, PROXY] {
            assert_eq!(route(&g.allowed, false, "127.0.0.1", port), None, "{port}");
            assert_eq!(route(&g.allowed, true, "127.0.0.1", port), None, "{port}");
        }
        assert_eq!(
            route(&g.allowed, false, "127.0.0.1", 3000),
            Some(Route::Loopback(3000))
        );
        for host in ["localhost", "0.0.0.0", "10.0.0.1", ""] {
            assert_eq!(route(&g.allowed, false, host, 3000), None, "{host}");
        }
    }

    #[test]
    fn the_tree_proxy_port_is_the_proxy_only_when_asked_for_as_one() {
        let p = u32::from(PROXY);
        // The proxy, asked for.
        let g = Grant::new(
            "s",
            &requested(&[3000, PROXY]),
            &answer(&[3000, p], &[]),
            true,
        );
        assert!(g.complete && g.status.tree_proxy);
        assert_eq!(g.status.at_localhost, [3000]);
        assert_eq!(
            route(&g.allowed, true, "127.0.0.1", PROXY),
            Some(Route::TreeProxy)
        );
        // Asked for, but taken in the guest.
        let g = Grant::new(
            "s",
            &requested(&[3000, PROXY]),
            &answer(&[3000], &[p]),
            true,
        );
        assert!(!g.complete && !g.status.tree_proxy);
        assert!(g.status.at_host_only.is_empty());
        assert_eq!(g.proxy_skipped.as_deref(), Some("in use"));
        assert_eq!(route(&g.allowed, true, "127.0.0.1", PROXY), None);
        // Without the proxy it is a host port like any other.
        let g = Grant::new("s", &requested(&[PROXY]), &answer(&[p], &[]), false);
        assert!(g.complete && !g.status.tree_proxy);
        assert_eq!(g.status.at_localhost, [PROXY]);
        assert_eq!(
            route(&g.allowed, false, "127.0.0.1", PROXY),
            Some(Route::Loopback(PROXY))
        );
        // Not asked for: neither, whatever the guest says.
        for proxy in [false, true] {
            let g = Grant::new("s", &requested(&[3000]), &answer(&[3000, p], &[p]), proxy);
            assert!(!g.status.tree_proxy);
            assert!(g.status.at_host_only.is_empty());
            assert_eq!(g.status.at_localhost, [3000]);
            assert_eq!(route(&g.allowed, proxy, "127.0.0.1", PROXY), None);
        }
    }

    pub(crate) type GuestSocket = tokio_tungstenite::WebSocketStream<TcpStream>;

    /// What the fake guest answers, and what it was asked.
    #[derive(Default)]
    pub(crate) struct GuestState {
        starts: Mutex<Vec<Vec<u32>>>,
        stops: AtomicUsize,
        /// Ports it reports as skipped.
        busy: Mutex<Vec<u32>>,
        /// Ports it claims to listen on without being asked.
        extra: Mutex<Vec<u32>>,
        refuse_socket: AtomicBool,
        fail_stop: AtomicBool,
        /// It takes sockets and never answers their upgrade.
        silent_socket: AtomicBool,
        /// Sockets it left without an answer.
        unanswered: AtomicUsize,
        /// Whether it has a hotspot.
        hotspot: AtomicBool,
        /// Spawn channels and volumes it was told to end.
        undone: Mutex<Vec<String>>,
        /// Starts are recorded, then wait for [`GuestState::release`].
        stall_start: AtomicBool,
        release: tokio::sync::Notify,
    }

    /// The runtime of this computer's Spaces: every one runs, and its
    /// daemon is at the port here.
    #[derive(Default)]
    struct Engine(Mutex<BTreeMap<String, u16>>);

    #[async_trait::async_trait]
    impl LocalRuntime for Engine {
        fn backend(&self) -> String {
            "fake".into()
        }

        async fn start(&self, _: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
            unimplemented!()
        }

        async fn stop(&self, _: &str) -> RuntimeResult<()> {
            unimplemented!()
        }

        async fn resume(&self, _: &str) -> RuntimeResult<LocalInstance> {
            unimplemented!()
        }

        async fn delete(&self, _: &str) -> RuntimeResult<()> {
            unimplemented!()
        }

        fn power_control(&self, _: &str) -> Option<PowerControl> {
            Some(PowerControl::Stop)
        }

        async fn list(&self) -> RuntimeResult<Vec<LocalSummary>> {
            Ok(Vec::new())
        }

        async fn status(&self, _: &str) -> RuntimeResult<InstanceStatus> {
            Ok(InstanceStatus::Running)
        }

        async fn set_network(
            &self,
            _: &str,
            _: &NetworkSettings,
        ) -> RuntimeResult<crate::network::Applied> {
            Ok(crate::network::Applied::Now)
        }

        async fn endpoints(&self, name: &str) -> RuntimeResult<LocalEndpoints> {
            let port = self.0.lock().unwrap()[name];
            Ok(LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: [(cua_sandbox_core::ENV_PORT, port)].into(),
                ..Default::default()
            })
        }
    }

    /// This computer, with Spaces that have a [`Guest`] each.
    pub(crate) struct Host {
        engine: Arc<Engine>,
        spaces: crate::Spaces,
        _home: tempfile::TempDir,
    }

    impl Host {
        fn new() -> Self {
            let engine = Arc::new(Engine::default());
            let home = tempfile::tempdir().unwrap();
            let spaces = crate::Spaces::builder()
                .home(home.path())
                .local_runtime(engine.clone())
                .build();
            Self {
                engine,
                spaces,
                _home: home,
            }
        }
    }

    /// A guest that answers `TunnelService` host port calls and takes the
    /// host's socket.
    pub(crate) struct Guest {
        state: Arc<GuestState>,
        sockets: mpsc::UnboundedReceiver<GuestSocket>,
        pub(crate) spaces: crate::Spaces,
        pub(crate) key: String,
        host: Arc<Host>,
    }

    #[derive(Clone)]
    struct GuestTunnel(Arc<GuestState>);

    /// Implements the service with the calls these tests never make refused.
    macro_rules! guest_tunnel {
        ($($name:ident($req:ident) -> $resp:ident;)*) => {
            #[async_trait::async_trait]
            impl TunnelService for GuestTunnel {
                $(async fn $name(
                    &self,
                    _: Request<pb::$req>,
                ) -> std::result::Result<Response<pb::$resp>, Status> {
                    Err(Status::unimplemented(stringify!($name)))
                })*

                async fn start_hotspot(
                    &self,
                    _: Request<pb::StartHotspotRequest>,
                ) -> std::result::Result<Response<pb::StartHotspotResponse>, Status> {
                    self.0.hotspot.store(true, Ordering::SeqCst);
                    Ok(Response::new(pb::StartHotspotResponse {
                        // Always the same: a guest names its hotspots.
                        hotspot_id: "h".into(),
                        ws_path: "/hotspot?ticket=t".into(),
                        socks_address: "127.0.0.1:1080".into(),
                        ..Default::default()
                    }))
                }

                async fn stop_hotspot(
                    &self,
                    _: Request<pb::StopHotspotRequest>,
                ) -> std::result::Result<Response<pb::StopHotspotResponse>, Status> {
                    self.0.hotspot.store(false, Ordering::SeqCst);
                    Ok(Response::new(pb::StopHotspotResponse {}))
                }

                async fn get_hotspot_status(
                    &self,
                    _: Request<pb::GetHotspotStatusRequest>,
                ) -> std::result::Result<Response<pb::GetHotspotStatusResponse>, Status> {
                    let on = self.0.hotspot.load(Ordering::SeqCst);
                    let state = if on {
                        pb::HotspotState::Active
                    } else {
                        pb::HotspotState::Stopped
                    };
                    Ok(Response::new(pb::GetHotspotStatusResponse {
                        state: state.into(),
                        hotspot_id: if on { "h".into() } else { String::new() },
                        ..Default::default()
                    }))
                }

                async fn forward(
                    &self,
                    _: Request<pb::ForwardRequest>,
                ) -> std::result::Result<Response<pb::ForwardResponse>, Status> {
                    Ok(Response::new(pb::ForwardResponse {
                        ws_path: "/tunnel?ticket=t".into(),
                        ..Default::default()
                    }))
                }

                async fn start_spawn(
                    &self,
                    _: Request<pb::StartSpawnRequest>,
                ) -> std::result::Result<Response<pb::StartSpawnResponse>, Status> {
                    Ok(Response::new(pb::StartSpawnResponse {
                        spawn_id: "s".into(),
                        ws_path: "/spawn?ticket=t".into(),
                        ..Default::default()
                    }))
                }

                async fn stop_spawn(
                    &self,
                    r: Request<pb::StopSpawnRequest>,
                ) -> std::result::Result<Response<pb::StopSpawnResponse>, Status> {
                    self.0.undone.lock().unwrap().push(r.into_inner().spawn_id);
                    Ok(Response::new(pb::StopSpawnResponse {}))
                }

                async fn start_host_ports(
                    &self,
                    request: Request<pb::StartHostPortsRequest>,
                ) -> std::result::Result<Response<pb::StartHostPortsResponse>, Status> {
                    let ports = request.into_inner().ports;
                    self.0.starts.lock().unwrap().push(ports.clone());
                    if self.0.stall_start.load(Ordering::SeqCst) {
                        self.0.release.notified().await;
                    }
                    let busy = self.0.busy.lock().unwrap().clone();
                    let (skipped, mut listening): (Vec<u32>, Vec<u32>) =
                        ports.into_iter().partition(|p| busy.contains(p));
                    listening.extend(self.0.extra.lock().unwrap().iter());
                    let mut resp = answer(&listening, &skipped);
                    resp.ws_path = "/hostports?ticket=t".into();
                    Ok(Response::new(resp))
                }

                async fn stop_host_ports(
                    &self,
                    _: Request<pb::StopHostPortsRequest>,
                ) -> std::result::Result<Response<pb::StopHostPortsResponse>, Status> {
                    self.0.stops.fetch_add(1, Ordering::SeqCst);
                    if self.0.fail_stop.load(Ordering::SeqCst) {
                        return Err(Status::internal("not now"));
                    }
                    Ok(Response::new(pb::StopHostPortsResponse {}))
                }
            }
        };
    }

    guest_tunnel! {
        list_forwards(ListForwardsRequest) -> ListForwardsResponse;
        close_forward(CloseForwardRequest) -> CloseForwardResponse;
        start_exit(StartExitRequest) -> StartExitResponse;
        stop_exit(StopExitRequest) -> StopExitResponse;
        get_spawn_status(GetSpawnStatusRequest) -> GetSpawnStatusResponse;
        publish_share_slot(PublishShareSlotRequest) -> PublishShareSlotResponse;
        unpublish_share_slot(UnpublishShareSlotRequest) -> UnpublishShareSlotResponse;
        list_share_slots(ListShareSlotsRequest) -> ListShareSlotsResponse;
    }

    #[async_trait::async_trait]
    impl StreamService for GuestTunnel {
        async fn list_targets(
            &self,
            _: Request<pb::ListTargetsRequest>,
        ) -> std::result::Result<Response<pb::ListTargetsResponse>, Status> {
            Err(Status::unimplemented("list_targets"))
        }

        async fn open_media(
            &self,
            _: Request<pb::OpenMediaRequest>,
        ) -> std::result::Result<Response<pb::OpenMediaResponse>, Status> {
            Ok(Response::new(pb::OpenMediaResponse {
                ws_path: "/media?ticket=t".into(),
                ticket_expires_at: Some(pbjson_types::Timestamp {
                    seconds: i64::MAX,
                    nanos: 0,
                }),
                ..Default::default()
            }))
        }

        async fn set_preferences(
            &self,
            _: Request<pb::SetPreferencesRequest>,
        ) -> std::result::Result<Response<pb::SetPreferencesResponse>, Status> {
            Err(Status::unimplemented("set_preferences"))
        }

        async fn request_keyframe(
            &self,
            _: Request<pb::RequestKeyframeRequest>,
        ) -> std::result::Result<Response<pb::RequestKeyframeResponse>, Status> {
            Err(Status::unimplemented("request_keyframe"))
        }

        async fn close_media(
            &self,
            _: Request<pb::CloseMediaRequest>,
        ) -> std::result::Result<Response<pb::CloseMediaResponse>, Status> {
            Err(Status::unimplemented("close_media"))
        }
    }

    #[async_trait::async_trait]
    impl VolumeService for GuestTunnel {
        async fn attach_volume(
            &self,
            _: Request<pb::AttachVolumeRequest>,
        ) -> std::result::Result<Response<pb::AttachVolumeResponse>, Status> {
            Ok(Response::new(pb::AttachVolumeResponse {
                volume_id: "v".into(),
                ws_path: "/volume?ticket=t".into(),
                ..Default::default()
            }))
        }

        async fn detach_volume(
            &self,
            r: Request<pb::DetachVolumeRequest>,
        ) -> std::result::Result<Response<pb::DetachVolumeResponse>, Status> {
            self.0.undone.lock().unwrap().push(r.into_inner().volume_id);
            Ok(Response::new(pb::DetachVolumeResponse {}))
        }

        async fn get_volume_status(
            &self,
            _: Request<pb::GetVolumeStatusRequest>,
        ) -> std::result::Result<Response<pb::GetVolumeStatusResponse>, Status> {
            Err(Status::unimplemented("get_volume_status"))
        }
    }

    /// Says the guest can publish host ports, has a hotspot, spawns, mounts
    /// volumes and streams its desktop; the other
    /// calls are refused.
    macro_rules! guest_system {
        ($($name:ident($req:ident) -> $resp:ident;)*) => {
            #[async_trait::async_trait]
            impl SystemService for GuestTunnel {
                type DiagnoseStream = futures_util::stream::Empty<
                    std::result::Result<pb::DiagnoseResponse, Status>,
                >;

                $(async fn $name(
                    &self,
                    _: Request<pb::$req>,
                ) -> std::result::Result<Response<pb::$resp>, Status> {
                    Err(Status::unimplemented(stringify!($name)))
                })*

                async fn diagnose(
                    &self,
                    _: Request<pb::DiagnoseRequest>,
                ) -> std::result::Result<Response<Self::DiagnoseStream>, Status> {
                    Err(Status::unimplemented("diagnose"))
                }

                async fn get_capabilities(
                    &self,
                    _: Request<pb::GetCapabilitiesRequest>,
                ) -> std::result::Result<Response<pb::GetCapabilitiesResponse>, Status> {
                    Ok(Response::new(pb::GetCapabilitiesResponse {
                        features: [FEATURE, "hotspot", "spawn", "volume.mount", "desktop_stream"]
                            .map(|name| pb::Feature {
                                name: name.into(),
                                supported: true,
                                ..Default::default()
                            })
                            .into(),
                        ..Default::default()
                    }))
                }
            }
        };
    }

    guest_system! {
        init(InitRequest) -> InitResponse;
        health(HealthRequest) -> HealthResponse;
        metrics(MetricsRequest) -> MetricsResponse;
        shutdown(ShutdownRequest) -> ShutdownResponse;
        diagnose_once(DiagnoseOnceRequest) -> DiagnoseOnceResponse;
        create_viewer_ticket(CreateViewerTicketRequest) -> CreateViewerTicketResponse;
        attach_relay(AttachRelayRequest) -> AttachRelayResponse;
        detach_relay(DetachRelayRequest) -> DetachRelayResponse;
    }

    impl Guest {
        pub(crate) async fn start() -> Self {
            Self::on(&Arc::new(Host::new()), "a").await
        }

        /// The running Space `name` on `host`, connected.
        async fn on(host: &Arc<Host>, name: &str) -> Self {
            let state = Arc::new(GuestState::default());
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (rpc_tx, rpc_rx) = mpsc::channel::<std::io::Result<TcpStream>>(16);
            let (socket_tx, sockets) = mpsc::unbounded_channel();
            let front = state.clone();
            tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((stream, _)) = listener.accept().await {
                    let mut head = [0u8; 3];
                    while stream.peek(&mut head).await.unwrap_or(3) < 3 {
                        tokio::task::yield_now().await;
                    }
                    if &head != b"GET" {
                        let _ = rpc_tx.send(Ok(stream)).await;
                    } else if front.silent_socket.load(Ordering::SeqCst) {
                        front.unanswered.fetch_add(1, Ordering::SeqCst);
                        held.push(stream);
                    } else if !front.refuse_socket.load(Ordering::SeqCst) {
                        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                        let _ = socket_tx.send(ws);
                    }
                }
            });
            tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(SystemServiceServer::new(GuestTunnel(state.clone())))
                    .add_service(TunnelServiceServer::new(GuestTunnel(state.clone())))
                    .add_service(VolumeServiceServer::new(GuestTunnel(state.clone())))
                    .add_service(StreamServiceServer::new(GuestTunnel(state.clone())))
                    .serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(rpc_rx)),
            );
            host.engine.0.lock().unwrap().insert(name.into(), port);
            let spaces = host.spaces.clone();
            let record = LocalState {
                name: name.into(),
                runtime_type: "fake".into(),
                host: "127.0.0.1".into(),
                api_port: port,
                status: "running".into(),
                extra: [("env_token".to_string(), "t".into())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            let sandboxes = spaces.sandboxes().state();
            sandboxes.save(&SandboxState::Local(record)).unwrap();
            let key = format!("local:{name}");
            assert!(spaces.space(&key).await.unwrap().supports(FEATURE));
            Self {
                state,
                sockets,
                spaces,
                key,
                host: host.clone(),
            }
        }

        /// Saves `ports` as the Space's `localhost` ports; none closes it.
        fn set_ports(&self, ports: &[u16]) {
            let mut settings = NetworkSettings::preset(if ports.is_empty() {
                NetworkPreset::Internet
            } else {
                NetworkPreset::Localhost
            });
            settings.localhost_ports = ports.to_vec();
            self.spaces
                .registry()
                .update_meta(&self.key, |m| m.network = Some(settings))
                .unwrap();
        }

        /// [`crate::Spaces::reconcile_host_ports`] in the background.
        fn reconcile(&self) -> tokio::task::JoinHandle<Result<()>> {
            let (spaces, key) = (self.spaces.clone(), self.key.clone());
            tokio::spawn(async move { spaces.reconcile_host_ports(&key).await })
        }

        /// Waits until the guest was asked to start `n` times.
        async fn started(&self, n: usize) {
            within(async {
                while self.starts().len() < n {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
        }

        /// Lets stalled starts, and those to come, answer.
        fn release(&self) {
            self.state.stall_start.store(false, Ordering::SeqCst);
            self.state.release.notify_waiters();
        }

        fn gates(&self) -> usize {
            self.spaces.inner.host_ports.gates.lock().unwrap().len()
        }

        async fn apply(&self, ports: &[u16], proxy: bool) -> Result<()> {
            self.spaces
                .apply_host_ports(&self.key, true, ports, proxy)
                .await
        }

        async fn status(&self) -> Option<HostPortsStatus> {
            self.spaces.host_ports_status(&self.key).await
        }

        fn has_entry(&self) -> bool {
            self.spaces.inner.host_ports.keys().contains(&self.key)
        }

        fn starts(&self) -> Vec<Vec<u32>> {
            self.state.starts.lock().unwrap().clone()
        }

        fn stops(&self) -> usize {
            self.state.stops.load(Ordering::SeqCst)
        }

        pub(crate) async fn socket(&mut self) -> GuestSocket {
            within(self.sockets.recv())
                .await
                .expect("the host's socket")
        }
    }

    pub(crate) async fn within<F: std::future::Future>(f: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(10), f)
            .await
            .expect("within 10 s")
    }

    pub(crate) async fn send(ws: &mut GuestSocket, frame: Frame) {
        ws.send(tungstenite::Message::Binary(frame.encode().into()))
            .await
            .unwrap();
    }

    pub(crate) async fn next(ws: &mut GuestSocket) -> Frame {
        let m = within(ws.next()).await.unwrap().unwrap();
        Frame::decode(&m.into_data()).unwrap()
    }

    pub(crate) async fn open(ws: &mut GuestSocket, stream: u32, port: u16) -> Frame {
        let host = "127.0.0.1".to_string();
        send(ws, Frame::Open { stream, host, port }).await;
        next(ws).await
    }

    #[tokio::test]
    async fn a_child_that_cannot_follow_does_not_hold_up_the_others() {
        let host = Arc::new(Host::new());
        let root = Guest::on(&host, "a").await;
        let child = Guest::on(&host, "b").await;
        let registry = root.spaces.registry();
        // The first in the list runs elsewhere and can't be changed here.
        for id in ["direct:192.0.2.1:3211", child.key.as_str()] {
            registry
                .update_meta(id, |m| {
                    m.parent = Some(root.key.clone());
                    m.root = Some(root.key.clone());
                    m.network = Some(NetworkSettings::internet());
                })
                .unwrap();
        }
        let closed = NetworkSettings::none();
        let r = root.spaces.set_network(&root.key, &closed, false, false);
        assert_eq!(r.await.unwrap_err().tag(), "wrong_provider");
        for key in [&root.key, &child.key] {
            assert_eq!(registry.meta(key).unwrap().network, Some(closed.clone()));
        }
    }

    #[tokio::test]
    async fn a_guest_reaches_the_requested_port_and_no_other() {
        let mut guest = Guest::start().await;
        let listed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let private = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listed_port = listed.local_addr().unwrap().port();
        let private_port = private.local_addr().unwrap().port();
        *guest.state.extra.lock().unwrap() = vec![private_port.into(), PROXY.into(), 0];
        guest.apply(&[listed_port], false).await.unwrap();
        let status = guest.status().await.unwrap();
        assert_eq!(status.at_localhost, [listed_port]);
        assert!(status.at_host_only.is_empty() && !status.tree_proxy);

        let mut ws = guest.socket().await;
        for (stream, port) in [(1, private_port), (2, PROXY), (3, 0)] {
            assert!(matches!(
                open(&mut ws, stream, port).await,
                Frame::OpenErr { stream: s, .. } if s == stream
            ));
        }
        assert_eq!(
            open(&mut ws, 4, listed_port).await,
            Frame::OpenOk { stream: 4 }
        );
        within(listed.accept()).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), private.accept())
                .await
                .is_err(),
            "the private port was never dialed"
        );
    }

    #[tokio::test]
    async fn the_tree_proxy_is_served_in_memory_and_shadows_a_listed_port() {
        let mut guest = Guest::start().await;
        guest.apply(&[PROXY], true).await.unwrap();
        assert_eq!(guest.starts(), [vec![u32::from(PROXY)]], "asked for once");
        let status = guest.status().await.unwrap();
        assert!(status.tree_proxy && status.at_localhost.is_empty());
        assert_eq!(
            status.at_host_only,
            [(PROXY, TAKEN_BY_TREE_PROXY.to_string())]
        );
        let mut ws = guest.socket().await;
        assert_eq!(open(&mut ws, 1, PROXY).await, Frame::OpenOk { stream: 1 });
        // The proxy itself answers the SOCKS5 greeting.
        let bytes = vec![5, 1, 0];
        send(&mut ws, Frame::Data { stream: 1, bytes }).await;
        assert_eq!(
            next(&mut ws).await,
            Frame::Data {
                stream: 1,
                bytes: vec![5, 0]
            }
        );
        drop(ws);

        // The shadowed port is no reason to publish again, but the proxy
        // going away is, although the port numbers stay the same.
        let mut guest = Guest::start().await;
        guest.apply(&[PROXY], true).await.unwrap();
        guest.apply(&[PROXY], true).await.unwrap();
        assert_eq!(guest.starts().len(), 1);
        let _first = guest.socket().await;
        guest.apply(&[PROXY], false).await.unwrap();
        assert_eq!(guest.starts().len(), 2);
        let status = guest.status().await.unwrap();
        assert!(!status.tree_proxy);
        assert_eq!(status.at_localhost, [PROXY]);
    }

    #[tokio::test]
    async fn a_listed_port_neither_side_gets_says_why() {
        let guest = Guest::start().await;
        *guest.state.busy.lock().unwrap() = vec![PROXY.into()];
        guest.apply(&[PROXY], true).await.unwrap();
        let status = guest.status().await.unwrap();
        assert!(!status.tree_proxy && status.at_localhost.is_empty());
        assert_eq!(status.at_host_only, [(PROXY, "in use".to_string())]);
    }

    #[tokio::test]
    async fn a_space_that_does_not_answer_holds_up_no_other() {
        let a = Guest::start().await;
        let b = Guest::on(&a.host, "b").await;
        a.set_ports(&[3000]);
        b.set_ports(&[5432]);
        a.state.stall_start.store(true, Ordering::SeqCst);
        let stalled = a.reconcile();
        a.started(1).await;

        // Well inside the time the stalled call is given.
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(a.status().await, None);
            assert_eq!(b.status().await, None);
            b.reconcile().await.unwrap().unwrap();
            assert_eq!(b.status().await.unwrap().at_localhost, [5432]);
            assert!(b.has_entry() && !a.has_entry());
        })
        .await
        .expect("not held up");
        assert!(!stalled.is_finished());

        a.release();
        within(stalled).await.unwrap().unwrap();
        assert_eq!(a.status().await.unwrap().at_localhost, [3000]);
        assert_eq!(a.gates(), 0);
    }

    #[tokio::test]
    async fn a_start_that_is_not_answered_in_time_stops_the_guest() {
        let guest = Guest::start().await;
        guest.set_ports(&[3000]);
        guest.state.stall_start.store(true, Ordering::SeqCst);
        let pass = guest.reconcile();
        guest.started(1).await;
        tokio::time::pause();
        tokio::time::advance(SOCKET_TIMEOUT).await;
        tokio::time::resume();
        let e = within(pass).await.unwrap().unwrap_err();
        assert!(e.to_string().contains("did not answer"), "{e}");
        assert_eq!((guest.starts().len(), guest.stops()), (1, 1));
        assert_eq!(guest.status().await, None);
        assert!(!guest.has_entry());
        assert_eq!(guest.gates(), 0);

        // The next pass finds it answering again.
        guest.release();
        within(guest.reconcile()).await.unwrap().unwrap();
        assert_eq!(guest.status().await.unwrap().at_localhost, [3000]);
    }

    #[tokio::test]
    async fn a_pass_that_waited_does_not_bring_revoked_ports_back() {
        let guest = Guest::start().await;
        guest.set_ports(&[3000]);
        guest.state.stall_start.store(true, Ordering::SeqCst);
        let first = guest.reconcile();
        guest.started(1).await;
        // Arrives while these ports are open, and gets its turn after they
        // were closed.
        guest.set_ports(&[3000, 5432]);
        let second = guest.reconcile();
        let third = guest.reconcile();
        tokio::time::sleep(Duration::from_millis(100)).await;
        guest.set_ports(&[]);
        assert_eq!(guest.starts().len(), 1, "one pass at a time");
        assert_eq!(guest.stops(), 0);

        guest.release();
        for pass in [first, second, third] {
            within(pass).await.unwrap().unwrap();
        }
        assert_eq!(guest.starts(), [vec![3000]]);
        assert!(guest.stops() >= 1);
        assert_eq!(guest.status().await, None);
        assert!(!guest.has_entry());
        assert_eq!(guest.gates(), 0);
    }

    #[tokio::test]
    async fn a_gate_goes_with_its_last_pass() {
        let table = HostPortsTable::default();
        let count = || table.gates.lock().unwrap().len();
        let held = within(table.gate("a")).await;
        let other = within(table.gate("b")).await;
        assert_eq!(count(), 2);
        drop(other);
        assert_eq!(count(), 1);
        // A pass that gave up waiting leaves the holder's gate alone.
        let wait = Duration::from_millis(10);
        assert!(tokio::time::timeout(wait, table.gate("a")).await.is_err());
        assert_eq!(count(), 1);
        let (next, ()) = tokio::join!(within(table.gate("a")), async { drop(held) });
        assert_eq!(count(), 1);
        drop(next);
        assert_eq!(count(), 0);
    }

    #[tokio::test]
    async fn a_failed_socket_stops_the_guest() {
        let guest = Guest::start().await;
        guest.state.refuse_socket.store(true, Ordering::SeqCst);
        assert!(guest.apply(&[3000], false).await.is_err());
        assert_eq!((guest.starts().len(), guest.stops()), (1, 1));
        assert_eq!(guest.status().await, None);
    }

    #[tokio::test]
    async fn the_same_ports_in_any_order_keep_the_session() {
        let guest = Guest::start().await;
        guest.apply(&[5432, 3000, 0, 3000], false).await.unwrap();
        guest.apply(&[3000, 5432], false).await.unwrap();
        assert_eq!(guest.starts(), [vec![3000, 5432]]);
        assert_eq!(guest.stops(), 0);
    }

    #[tokio::test]
    async fn turning_host_ports_off_stops_the_guest() {
        let guest = Guest::start().await;
        guest.apply(&[3000], false).await.unwrap();
        // A guest that fails to stop is asked again.
        guest.state.fail_stop.store(true, Ordering::SeqCst);
        assert!(guest.apply(&[], false).await.is_err());
        assert_eq!(guest.stops(), 1);
        assert_eq!(guest.status().await, None);
        assert!(guest.has_entry());
        guest.state.fail_stop.store(false, Ordering::SeqCst);
        guest.apply(&[], false).await.unwrap();
        assert_eq!(guest.stops(), 2);
        assert!(!guest.has_entry());
    }

    #[tokio::test]
    async fn turning_off_stops_a_session_this_process_did_not_start() {
        let guest = Guest::start().await;
        guest.apply(&[0], false).await.unwrap();
        assert_eq!((guest.starts().len(), guest.stops()), (0, 1));
    }

    #[tokio::test]
    async fn a_space_that_stopped_is_forgotten_without_a_call() {
        let guest = Guest::start().await;
        guest.apply(&[3000], false).await.unwrap();
        guest
            .spaces
            .apply_host_ports(&guest.key, false, &[3000], false)
            .await
            .unwrap();
        assert!(!guest.has_entry());
        assert_eq!(guest.stops(), 0);
    }

    #[tokio::test]
    async fn a_skipped_port_is_tried_again() {
        let guest = Guest::start().await;
        *guest.state.busy.lock().unwrap() = vec![5432];
        guest.apply(&[3000, 5432], false).await.unwrap();
        let status = guest.status().await.unwrap();
        assert_eq!(status.at_localhost, [3000]);
        assert_eq!(status.at_host_only, [(5432, "in use".to_string())]);
        guest.state.busy.lock().unwrap().clear();
        guest.apply(&[3000, 5432], false).await.unwrap();
        assert_eq!((guest.starts().len(), guest.stops()), (2, 1));
        assert_eq!(guest.status().await.unwrap().at_localhost, [3000, 5432]);
        guest.apply(&[3000, 5432], false).await.unwrap();
        assert_eq!(guest.starts().len(), 2, "nothing left to retry");
    }

    #[tokio::test]
    async fn a_skipped_tree_proxy_is_tried_again() {
        let guest = Guest::start().await;
        *guest.state.busy.lock().unwrap() = vec![PROXY.into()];
        guest.apply(&[], true).await.unwrap();
        assert!(!guest.status().await.unwrap().tree_proxy);
        guest.state.busy.lock().unwrap().clear();
        guest.apply(&[], true).await.unwrap();
        assert!(guest.status().await.unwrap().tree_proxy);
        assert_eq!(guest.starts().len(), 2);
    }

    #[tokio::test]
    async fn a_retry_waits_for_open_connections() {
        let mut guest = Guest::start().await;
        let app = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = app.local_addr().unwrap().port();
        *guest.state.busy.lock().unwrap() = vec![PROXY.into()];
        guest.apply(&[port], true).await.unwrap();
        let mut ws = guest.socket().await;
        assert_eq!(open(&mut ws, 1, port).await, Frame::OpenOk { stream: 1 });
        guest.apply(&[port], true).await.unwrap();
        assert_eq!(guest.starts().len(), 1, "the open connection is kept");

        send(&mut ws, Frame::Close { stream: 1 }).await;
        assert_eq!(next(&mut ws).await, Frame::Close { stream: 1 });
        within(async {
            while guest.starts().len() < 2 {
                guest.apply(&[port], true).await.unwrap();
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_closed_socket_is_attached_again() {
        let mut guest = Guest::start().await;
        guest.apply(&[3000], false).await.unwrap();
        drop(guest.socket().await);
        within(async {
            while guest.starts().len() < 2 {
                guest.apply(&[3000], false).await.unwrap();
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    /// Runs `open` against a guest that takes its socket and never answers
    /// the upgrade, lets the time a socket gets pass, and returns the error.
    async fn left_unanswered<F, T>(guest: &Guest, open: impl FnOnce(Space) -> F) -> String
    where
        F: std::future::Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        guest.state.silent_socket.store(true, Ordering::SeqCst);
        let space = guest.spaces.space(&guest.key).await.unwrap();
        let opening = tokio::spawn(open(space));
        within(async {
            while guest.state.unanswered.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        tokio::time::pause();
        tokio::time::advance(SOCKET_TIMEOUT).await;
        tokio::time::resume();
        match within(opening).await.unwrap() {
            Ok(_) => panic!("a socket nobody answered opened"),
            Err(e) => e.to_string(),
        }
    }

    async fn no_dial(_: String, _: u16) -> std::io::Result<TcpStream> {
        Err(std::io::ErrorKind::ConnectionRefused.into())
    }

    #[tokio::test]
    async fn a_hotspot_socket_that_is_never_answered_fails_and_stops_the_hotspot() {
        let guest = Guest::start().await;
        let e = left_unanswered(&guest, |s| async move {
            s.start_hotspot(crate::hotspot::HotspotOptions::default())
                .await
        })
        .await;
        assert!(
            e.contains("hotspot socket") && e.contains("timed out"),
            "{e}"
        );
        assert!(!guest.state.hotspot.load(Ordering::SeqCst));
    }

    #[cfg(feature = "spaces-stream")]
    #[tokio::test]
    async fn a_ticket_expiry_no_calendar_holds_is_left_out() {
        let guest = Guest::start().await;
        let space = guest.spaces.space(&guest.key).await.unwrap();
        let ticket = space
            .open_stream(
                crate::stream::StreamTarget::Display(None),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(ticket.ticket_expires_at, None);
    }

    #[tokio::test]
    async fn a_tunnel_socket_that_is_never_answered_fails() {
        let guest = Guest::start().await;
        let e = left_unanswered(&guest, |s| async move { s.open_loopback(80).await }).await;
        assert!(
            e.contains("tunnel socket") && e.contains("timed out"),
            "{e}"
        );
    }

    #[cfg(feature = "spaces-spawn")]
    #[tokio::test]
    async fn a_spawn_socket_that_is_never_answered_fails_and_stops_the_channel() {
        let guest = Guest::start().await;
        let e = left_unanswered(
            &guest,
            |s| async move { s.start_spawn_with("c", no_dial).await },
        )
        .await;
        assert!(e.contains("spawn socket") && e.contains("timed out"), "{e}");
        assert_eq!(*guest.state.undone.lock().unwrap(), ["s"]);
    }

    #[cfg(feature = "spaces-volume")]
    #[tokio::test]
    async fn a_volume_socket_that_is_never_answered_fails_and_detaches_the_volume() {
        let guest = Guest::start().await;
        let e = left_unanswered(
            &guest,
            |s| async move { s.attach_volume(no_dial, None).await },
        )
        .await;
        assert!(
            e.contains("volume socket") && e.contains("timed out"),
            "{e}"
        );
        assert_eq!(*guest.state.undone.lock().unwrap(), ["v"]);
    }
}
