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
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

use crate::error::{Error, Result};
use crate::hotspot::ExitStream;
use crate::space::Space;
use cua_spacesd_client::pb;

/// The capability a guest that publishes host ports advertises.
pub const FEATURE: &str = crate::topology::HOST_PORTS_FEATURE;

/// How long a guest may take to accept the host's socket.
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
        let skipped: BTreeMap<u16, String> = resp
            .skipped
            .iter()
            .filter_map(|s| Some((known(s.port)?, s.reason.clone())))
            .filter(|(p, _)| !allowed.contains(p))
            .collect();
        let is_proxy = |p: u16| proxy && p == crate::tree_proxy::PORT;
        Self {
            status: HostPortsStatus {
                at_localhost: allowed.iter().copied().filter(|p| !is_proxy(*p)).collect(),
                at_host_only: skipped.into_iter().filter(|(p, _)| !is_proxy(*p)).collect(),
                tree_proxy: allowed.iter().any(|p| is_proxy(*p)),
            },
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

/// The sessions this process keeps.
pub(crate) type HostPortsTable = tokio::sync::Mutex<BTreeMap<String, HostPortsRun>>;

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
        let resp = self
            .spacesd()?
            .tunnel()
            .start_host_ports(pb::StartHostPortsRequest {
                ports: requested.iter().map(|p| u32::from(*p)).collect(),
                ticket_ttl: None,
            })
            .await
            .map_err(cua_spacesd_client::Error::from)?
            .into_inner();
        match self.serve_host_ports(&requested, &resp, proxy).await {
            Ok(session) => Ok(session),
            Err(e) => {
                // The guest listens already; nobody would answer there.
                self.stop_host_ports_or_log().await;
                Err(e)
            }
        }
    }

    /// Attaches this process to the session the guest started.
    async fn serve_host_ports(
        &self,
        requested: &BTreeSet<u16>,
        resp: &pb::StartHostPortsResponse,
        proxy: Option<crate::Spaces>,
    ) -> Result<Session> {
        let mut request = self
            .websocket_url(&resp.ws_path)?
            .into_client_request()
            .map_err(|e| Error::Stream(e.to_string()))?;
        for (k, v) in self.websocket_headers().await? {
            if let (Ok(k), Ok(v)) = (
                http::HeaderName::from_bytes(k.as_bytes()),
                http::HeaderValue::from_str(&v),
            ) {
                request.headers_mut().insert(k, v);
            }
        }
        cua_spacesd_client::transport::ensure_crypto_provider();
        let connect = tokio_tungstenite::connect_async(request);
        let (ws, _) = tokio::time::timeout(SOCKET_TIMEOUT, connect)
            .await
            .map_err(|_| Error::Stream("host ports socket: the Space did not answer".into()))?
            .map_err(|e| Error::Stream(format!("host ports socket: {e}")))?;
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
        let settings = crate::network::settings_of(self.inner.registry.meta(key).as_ref());
        let ports = published_ports(&settings);
        let running = self.is_running(key);
        // A container that can't reach part of its tree by a route gets the
        // tree proxy on its loopback.
        let proxy = running && self.wants_tree_proxy(key, &settings).await;
        tracing::debug!(space = %key, running, proxy, ports = ?ports, "host ports reconcile");
        self.apply_host_ports(key, running, &ports, proxy).await
    }

    /// Publishes `listed` (and the tree proxy, with `proxy`) in Space `key`,
    /// or stops what is published there when neither is wanted.
    async fn apply_host_ports(
        &self,
        key: &str,
        running: bool,
        listed: &[u16],
        proxy: bool,
    ) -> Result<()> {
        let mut ports = requested(listed);
        let shadowed = proxy && !ports.insert(crate::tree_proxy::PORT);
        let ports: Vec<u16> = ports.into_iter().collect();
        let mut table = self.inner.host_ports.lock().await;
        if !running {
            table.remove(key);
            return Ok(());
        }
        if ports.is_empty() {
            if let Some(run) = table.get_mut(key) {
                run.close();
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
        if table.get(key).is_some_and(|r| r.keeps(&ports, proxy)) {
            return Ok(());
        }
        let replaces = table.get_mut(key).map(HostPortsRun::close).is_some();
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
            session
                .status
                .at_host_only
                .push((crate::tree_proxy::PORT, TAKEN_BY_TREE_PROXY.into()));
            session.status.at_host_only.sort();
        }
        table.insert(
            key.to_string(),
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
        self.inner
            .host_ports
            .lock()
            .await
            .get(key)
            .filter(|r| !r.ports.is_empty())
            .map(|r| r.session.status.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::{NetworkPreset, NetworkSettings};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use cua_hotspot::Frame;
    use cua_proto::env::v1::system_service_server::{SystemService, SystemServiceServer};
    use cua_proto::env::v1::tunnel_service_server::{TunnelService, TunnelServiceServer};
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

    type GuestSocket = tokio_tungstenite::WebSocketStream<TcpStream>;

    /// What the fake guest answers, and what it was asked.
    #[derive(Default)]
    struct GuestState {
        starts: Mutex<Vec<Vec<u32>>>,
        stops: AtomicUsize,
        /// Ports it reports as skipped.
        busy: Mutex<Vec<u32>>,
        /// Ports it claims to listen on without being asked.
        extra: Mutex<Vec<u32>>,
        refuse_socket: AtomicBool,
        fail_stop: AtomicBool,
    }

    /// A guest that answers `TunnelService` host port calls and takes the
    /// host's socket.
    struct Guest {
        state: Arc<GuestState>,
        sockets: mpsc::UnboundedReceiver<GuestSocket>,
        spaces: crate::Spaces,
        key: String,
        _home: tempfile::TempDir,
    }

    #[derive(Clone)]
    struct GuestTunnel(Arc<GuestState>);

    /// Implements the service with the calls host ports never make refused.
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

                async fn start_host_ports(
                    &self,
                    request: Request<pb::StartHostPortsRequest>,
                ) -> std::result::Result<Response<pb::StartHostPortsResponse>, Status> {
                    let ports = request.into_inner().ports;
                    self.0.starts.lock().unwrap().push(ports.clone());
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
        forward(ForwardRequest) -> ForwardResponse;
        list_forwards(ListForwardsRequest) -> ListForwardsResponse;
        close_forward(CloseForwardRequest) -> CloseForwardResponse;
        start_hotspot(StartHotspotRequest) -> StartHotspotResponse;
        stop_hotspot(StopHotspotRequest) -> StopHotspotResponse;
        get_hotspot_status(GetHotspotStatusRequest) -> GetHotspotStatusResponse;
        start_exit(StartExitRequest) -> StartExitResponse;
        stop_exit(StopExitRequest) -> StopExitResponse;
        start_spawn(StartSpawnRequest) -> StartSpawnResponse;
        stop_spawn(StopSpawnRequest) -> StopSpawnResponse;
        get_spawn_status(GetSpawnStatusRequest) -> GetSpawnStatusResponse;
        publish_share_slot(PublishShareSlotRequest) -> PublishShareSlotResponse;
        unpublish_share_slot(UnpublishShareSlotRequest) -> UnpublishShareSlotResponse;
        list_share_slots(ListShareSlotsRequest) -> ListShareSlotsResponse;
    }

    /// Says the guest can publish host ports; the other calls are refused.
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
                        features: vec![pb::Feature {
                            name: FEATURE.into(),
                            supported: true,
                            ..Default::default()
                        }],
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
        async fn start() -> Self {
            let state = Arc::new(GuestState::default());
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let authority = listener.local_addr().unwrap().to_string();
            let (rpc_tx, rpc_rx) = mpsc::channel::<std::io::Result<TcpStream>>(16);
            let (socket_tx, sockets) = mpsc::unbounded_channel();
            let front = state.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let mut head = [0u8; 3];
                    while stream.peek(&mut head).await.unwrap_or(3) < 3 {
                        tokio::task::yield_now().await;
                    }
                    if &head != b"GET" {
                        let _ = rpc_tx.send(Ok(stream)).await;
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
                    .serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(rpc_rx)),
            );
            let home = tempfile::tempdir().unwrap();
            let spaces = crate::Spaces::builder().home(home.path()).build();
            let url = format!("http://{authority}");
            let key = spaces.add(&url, None, None).await.unwrap().id;
            Self {
                state,
                sockets,
                spaces,
                key,
                _home: home,
            }
        }

        async fn apply(&self, ports: &[u16], proxy: bool) -> Result<()> {
            self.spaces
                .apply_host_ports(&self.key, true, ports, proxy)
                .await
        }

        async fn status(&self) -> Option<HostPortsStatus> {
            self.spaces.host_ports_status(&self.key).await
        }

        async fn has_entry(&self) -> bool {
            self.spaces
                .inner
                .host_ports
                .lock()
                .await
                .contains_key(&self.key)
        }

        fn starts(&self) -> Vec<Vec<u32>> {
            self.state.starts.lock().unwrap().clone()
        }

        fn stops(&self) -> usize {
            self.state.stops.load(Ordering::SeqCst)
        }

        async fn socket(&mut self) -> GuestSocket {
            within(self.sockets.recv())
                .await
                .expect("the host's socket")
        }
    }

    async fn within<F: std::future::Future>(f: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(10), f)
            .await
            .expect("within 10 s")
    }

    async fn send(ws: &mut GuestSocket, frame: Frame) {
        ws.send(tungstenite::Message::Binary(frame.encode().into()))
            .await
            .unwrap();
    }

    async fn next(ws: &mut GuestSocket) -> Frame {
        let m = within(ws.next()).await.unwrap().unwrap();
        Frame::decode(&m.into_data()).unwrap()
    }

    async fn open(ws: &mut GuestSocket, stream: u32, port: u16) -> Frame {
        let host = "127.0.0.1".to_string();
        send(ws, Frame::Open { stream, host, port }).await;
        next(ws).await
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
        assert!(guest.has_entry().await);
        guest.state.fail_stop.store(false, Ordering::SeqCst);
        guest.apply(&[], false).await.unwrap();
        assert_eq!(guest.stops(), 2);
        assert!(!guest.has_entry().await);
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
        assert!(!guest.has_entry().await);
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
}
