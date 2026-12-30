//! Typed client for a running `cua daemon`.

use crate::{
    Discovery, Error, Result, SandboxRecord,
    convert::{dur, info_from_pb, probe_to_pb, provider_to_pb},
    identity::version_key,
    runtime::CreateRequest,
};
use cua_proto::daemon::v1::{
    self as pb, daemon_service_client::DaemonServiceClient, pool_service_client::PoolServiceClient,
    runtime_service_client::RuntimeServiceClient, sandbox_service_client::SandboxServiceClient,
    space_service_client::SpaceServiceClient,
};
use cua_sandbox_core::{Probe, ProviderKind};
use http::HeaderValue;
use std::{path::PathBuf, time::Duration};
use tonic::transport::{Channel, Endpoint};

/// Where the daemon is. `Debug` redacts the token: it opens every call of the
/// daemon.
#[derive(Clone, PartialEq, Eq)]
pub enum DaemonAddress {
    /// Unix socket path.
    Socket(PathBuf),
    /// Loopback URL + token.
    Url {
        /// `http://127.0.0.1:<port>`.
        url: String,
        /// Bearer token.
        token: String,
    },
}

impl std::fmt::Debug for DaemonAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Socket(path) => f.debug_tuple("Socket").field(path).finish(),
            Self::Url { url, .. } => f
                .debug_struct("Url")
                .field("url", url)
                .field("token", &"<redacted>")
                .finish(),
        }
    }
}

impl DaemonAddress {
    /// Parses `address`: an `http(s)://` URL (needs `token`), a
    /// `unix:<path>` or a plain path. `None` uses the discovery file, then
    /// the default socket.
    pub fn resolve(address: Option<&str>, token: Option<String>) -> Result<Self> {
        match address.map(str::trim).filter(|a| !a.is_empty()) {
            Some(a) if a.starts_with("http://") || a.starts_with("https://") => {
                let token = token
                    .or_else(|| {
                        Discovery::read(&crate::default_discovery_path())
                            .filter(|d| d.loopback_url.as_deref() == Some(a))
                            .and_then(|d| d.token)
                    })
                    .ok_or_else(|| {
                        Error::InvalidArgument(format!("a token is required for {a}"))
                    })?;
                Ok(Self::Url {
                    url: a.trim_end_matches('/').to_string(),
                    token,
                })
            }
            Some(a) => Ok(Self::Socket(PathBuf::from(
                a.strip_prefix("unix:").unwrap_or(a),
            ))),
            None => {
                if let Some(d) = Discovery::read(&crate::default_discovery_path()) {
                    if cfg!(unix)
                        && let Some(s) = d.socket_path
                    {
                        return Ok(Self::Socket(PathBuf::from(s)));
                    }
                    if let (Some(url), Some(token)) = (d.loopback_url, d.token) {
                        return Ok(Self::Url { url, token });
                    }
                }
                Ok(Self::Socket(crate::default_socket_path()))
            }
        }
    }
}

/// Adds the loopback bearer token to every daemon call.
#[derive(Clone)]
pub struct Auth(Option<HeaderValue>);

impl tonic::service::Interceptor for Auth {
    fn call(
        &mut self,
        mut req: tonic::Request<()>,
    ) -> std::result::Result<tonic::Request<()>, tonic::Status> {
        if let Some(v) = &self.0 {
            req.metadata_mut().insert(
                "authorization",
                tonic::metadata::MetadataValue::try_from(v.as_bytes())
                    .map_err(|_| tonic::Status::internal("token"))?,
            );
        }
        Ok(req)
    }
}

/// The daemon channel.
pub type Chan = tonic::service::interceptor::InterceptedService<Channel, Auth>;

/// A client of `cua.daemon.v1`. Cheap to clone. Connects lazily.
#[derive(Clone)]
pub struct DaemonClient {
    channel: Chan,
    address: DaemonAddress,
}

impl std::fmt::Debug for DaemonClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let addr = match &self.address {
            DaemonAddress::Socket(p) => p.display().to_string(),
            DaemonAddress::Url { url, .. } => url.clone(),
        };
        f.debug_struct("DaemonClient")
            .field("address", &addr)
            .finish()
    }
}

/// Interval between HTTP/2 PING probes on an idle [`DaemonWatch`] connection.
const WATCH_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// How long [`DaemonWatch`] waits for an HTTP/2 PING reply before closing.
const WATCH_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long [`DaemonClient::connect_watched`] waits for the initial `GetInfo`.
const WATCH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// A live connection to a `cua daemon` paired with the identity returned by
/// `GetInfo`.
///
/// Created by [`DaemonClient::connect_watched`]. Keeps the underlying HTTP/2
/// connection open with idle keep-alive pings and resolves [`Self::closed`] as
/// soon as the peer closes the socket or stops answering pings, without issuing
/// periodic RPCs.
#[derive(Debug)]
pub struct DaemonWatch {
    /// Identity returned by `GetInfo` when the connection was established.
    pub info: pb::GetInfoResponse,
    closed: tokio::sync::watch::Receiver<bool>,
    client: DaemonClient,
}

impl DaemonWatch {
    /// Whether the underlying daemon connection has already closed.
    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Waits until the underlying daemon connection closes. Cancellation-safe.
    pub async fn closed(&mut self) {
        while !*self.closed.borrow_and_update() {
            if self.closed.changed().await.is_err() {
                return;
            }
        }
    }

    /// The daemon client backing this watch.
    pub fn client(&self) -> &DaemonClient {
        &self.client
    }
}

/// Parses an `http://` daemon URL into `(host, port)` with IPv6 brackets
/// stripped so it can be passed directly to `TcpStream::connect`.
fn url_host_port(url: &str) -> Result<(String, u16)> {
    let parsed = url::Url::parse(url)
        .map_err(|e| Error::InvalidArgument(format!("daemon url {url:?}: {e}")))?;
    if parsed.scheme() != "http" {
        return Err(Error::Unsupported(format!(
            "unsupported daemon URL scheme {:?} (only http:// is supported)",
            parsed.scheme()
        )));
    }
    let host = match parsed.host() {
        Some(url::Host::Domain(d)) => d.to_string(),
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => ip.to_string(),
        None => {
            return Err(Error::InvalidArgument(format!(
                "daemon url {url:?} has no host"
            )));
        }
    };
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| Error::InvalidArgument(format!("daemon url {url:?} has no port")))?;
    Ok((host, port))
}

/// Wraps a stream and signals `closed` once on EOF, I/O error, or drop.
struct TrackedIo<S> {
    inner: S,
    closed: Option<tokio::sync::watch::Sender<bool>>,
}

impl<S> TrackedIo<S> {
    fn new(inner: S, closed: tokio::sync::watch::Sender<bool>) -> Self {
        Self {
            inner,
            closed: Some(closed),
        }
    }

    fn signal_closed(&mut self) {
        if let Some(tx) = self.closed.take() {
            let _ = tx.send(true);
        }
    }
}

impl<S> Drop for TrackedIo<S> {
    fn drop(&mut self) {
        self.signal_closed();
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for TrackedIo<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let remaining = buf.remaining();
        let poll = std::pin::Pin::new(&mut this.inner).poll_read(cx, buf);
        match &poll {
            std::task::Poll::Ready(Ok(())) if remaining > 0 && buf.filled().len() == before => {
                this.signal_closed();
            }
            std::task::Poll::Ready(Err(_)) => {
                this.signal_closed();
            }
            _ => {}
        }
        poll
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for TrackedIo<S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let poll = std::pin::Pin::new(&mut this.inner).poll_write(cx, buf);
        if matches!(&poll, std::task::Poll::Ready(Err(_))) {
            this.signal_closed();
        }
        poll
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let poll = std::pin::Pin::new(&mut this.inner).poll_flush(cx);
        if matches!(&poll, std::task::Poll::Ready(Err(_))) {
            this.signal_closed();
        }
        poll
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let poll = std::pin::Pin::new(&mut this.inner).poll_shutdown(cx);
        if matches!(&poll, std::task::Poll::Ready(Err(_))) {
            this.signal_closed();
        }
        poll
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let poll = std::pin::Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        if matches!(&poll, std::task::Poll::Ready(Err(_))) {
            this.signal_closed();
        }
        poll
    }
}

/// Result of a service request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResult {
    /// Status.
    pub status: u16,
    /// Headers.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
}

impl DaemonClient {
    /// A lazy client for `address` (no I/O until the first call).
    pub fn new(address: DaemonAddress) -> Result<Self> {
        cua_spacesd_client::transport::ensure_crypto_provider();
        let (channel, token) = match &address {
            DaemonAddress::Url { url, token } => {
                let ch = Endpoint::from_shared(url.clone())
                    .map_err(|e| Error::InvalidArgument(e.to_string()))?
                    .connect_timeout(Duration::from_secs(5))
                    .connect_lazy();
                let v = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| Error::InvalidArgument("token".into()))?;
                (ch, Some(v))
            }
            #[cfg(unix)]
            DaemonAddress::Socket(path) => {
                let path = path.clone();
                let ch = Endpoint::from_static("http://cua-daemon.invalid")
                    .connect_timeout(Duration::from_secs(5))
                    .connect_with_connector_lazy(tower::service_fn(move |_: http::Uri| {
                        let path = path.clone();
                        async move {
                            let s = tokio::net::UnixStream::connect(path).await?;
                            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(s))
                        }
                    }));
                (ch, None)
            }
            #[cfg(not(unix))]
            DaemonAddress::Socket(p) => {
                return Err(Error::Unsupported(format!(
                    "Unix sockets are not available on this platform ({}); connect by URL",
                    p.display()
                )));
            }
        };
        Ok(Self {
            channel: tonic::service::interceptor::InterceptedService::new(channel, Auth(token)),
            address,
        })
    }

    /// The address.
    pub fn address(&self) -> &DaemonAddress {
        &self.address
    }

    /// Connects to `address` over a tracked HTTP/2 stream with idle keep-alive
    /// probes, issues `GetInfo` to confirm the daemon is answering, and returns
    /// a [`DaemonWatch`] that signals as soon as that underlying connection
    /// closes or stops answering keep-alive pings.
    pub async fn connect_watched(address: DaemonAddress) -> Result<DaemonWatch> {
        Self::connect_watched_with(
            address,
            WATCH_KEEPALIVE_INTERVAL,
            WATCH_KEEPALIVE_TIMEOUT,
            WATCH_PROBE_TIMEOUT,
        )
        .await
    }

    /// [`connect_watched`](Self::connect_watched) with explicit HTTP/2
    /// keep-alive and initial `GetInfo` probe timeouts.
    pub async fn connect_watched_with(
        address: DaemonAddress,
        keepalive_interval: Duration,
        keepalive_timeout: Duration,
        probe_timeout: Duration,
    ) -> Result<DaemonWatch> {
        cua_spacesd_client::transport::ensure_crypto_provider();
        let (closed_tx, closed_rx) = tokio::sync::watch::channel(false);
        let (channel, token) = match &address {
            DaemonAddress::Url { url, token } => {
                let (host, port) = url_host_port(url)?;
                let tx = closed_tx.clone();
                let ch = Endpoint::from_shared(url.clone())
                    .map_err(|e| Error::InvalidArgument(e.to_string()))?
                    .connect_timeout(Duration::from_secs(5))
                    .http2_keep_alive_interval(keepalive_interval)
                    .keep_alive_timeout(keepalive_timeout)
                    .keep_alive_while_idle(true)
                    .tcp_keepalive(Some(keepalive_interval))
                    .connect_with_connector_lazy(tower::service_fn(move |_: http::Uri| {
                        let host = host.clone();
                        let tx = tx.clone();
                        async move {
                            let s = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
                            let _ = s.set_nodelay(true);
                            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(TrackedIo::new(
                                s, tx,
                            )))
                        }
                    }));
                let v = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| Error::InvalidArgument("token".into()))?;
                (ch, Some(v))
            }
            #[cfg(unix)]
            DaemonAddress::Socket(path) => {
                let path = path.clone();
                let tx = closed_tx.clone();
                let ch = Endpoint::from_static("http://cua-daemon.invalid")
                    .connect_timeout(Duration::from_secs(5))
                    .http2_keep_alive_interval(keepalive_interval)
                    .keep_alive_timeout(keepalive_timeout)
                    .keep_alive_while_idle(true)
                    .connect_with_connector_lazy(tower::service_fn(move |_: http::Uri| {
                        let path = path.clone();
                        let tx = tx.clone();
                        async move {
                            let s = tokio::net::UnixStream::connect(path).await?;
                            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(TrackedIo::new(
                                s, tx,
                            )))
                        }
                    }));
                (ch, None)
            }
            #[cfg(not(unix))]
            DaemonAddress::Socket(p) => {
                return Err(Error::Unsupported(format!(
                    "Unix sockets are not available on this platform ({}); connect by URL",
                    p.display()
                )));
            }
        };
        let client = Self {
            channel: tonic::service::interceptor::InterceptedService::new(channel, Auth(token)),
            address,
        };
        let info = tokio::time::timeout(probe_timeout, client.info())
            .await
            .map_err(|_| Error::Transport("the cua daemon did not answer".into()))??;
        Ok(DaemonWatch {
            info,
            closed: closed_rx,
            client,
        })
    }

    fn sandboxes(&self) -> SandboxServiceClient<Chan> {
        SandboxServiceClient::new(self.channel.clone())
            .max_decoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
            .max_encoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
    }

    fn share_svc(&self) -> pb::share_service_client::ShareServiceClient<Chan> {
        pb::share_service_client::ShareServiceClient::new(self.channel.clone())
    }

    fn pools(&self) -> PoolServiceClient<Chan> {
        PoolServiceClient::new(self.channel.clone())
    }

    fn runtime(&self) -> RuntimeServiceClient<Chan> {
        RuntimeServiceClient::new(self.channel.clone())
            .max_decoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
            .max_encoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
    }

    fn daemon(&self) -> DaemonServiceClient<Chan> {
        DaemonServiceClient::new(self.channel.clone())
            .max_decoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
            .max_encoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
    }

    /// The raw Spaces client. Messages up to
    /// [`cua_spacesd_client::MAX_MESSAGE_BYTES`], as on the Space's own
    /// connection: a full-size screenshot (`get_desktop_state` of a 6K
    /// display) is larger than gRPC's 4 MiB default.
    pub fn spaces(&self) -> SpaceServiceClient<Chan> {
        SpaceServiceClient::new(self.channel.clone())
            .max_decoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
            .max_encoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
    }

    /// The raw `HostThreadService` client: what the host's cua-spacesd
    /// calls on this daemon's socket for the people the host is shared
    /// with (on the loopback listener, every caller is this machine's
    /// user).
    pub fn host_thread(
        &self,
    ) -> cua_proto::env::v1::host_thread_service_client::HostThreadServiceClient<Chan> {
        cua_proto::env::v1::host_thread_service_client::HostThreadServiceClient::new(
            self.channel.clone(),
        )
        .max_decoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
        .max_encoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
    }

    fn map(e: tonic::Status) -> Error {
        status_error(e)
    }

    /// `GetInfo`.
    pub async fn info(&self) -> Result<pb::GetInfoResponse> {
        Ok(self
            .daemon()
            .get_info(pb::GetInfoRequest {})
            .await
            .map_err(Self::map)?
            .into_inner())
    }

    /// `Shutdown`.
    pub async fn shutdown(&self) -> Result<()> {
        self.daemon()
            .shutdown(pb::ShutdownRequest {})
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `OpenMediaBridge`.
    pub async fn open_media_bridge(
        &self,
        name: &str,
        open_media_json: Option<String>,
    ) -> Result<pb::OpenMediaBridgeResponse> {
        Ok(self
            .daemon()
            .open_media_bridge(pb::OpenMediaBridgeRequest {
                name: name.into(),
                open_media_json: open_media_json.unwrap_or_default(),
            })
            .await
            .map_err(Self::map)?
            .into_inner())
    }

    /// `HostSpacesService.DiagnoseHost`: this machine's health as its
    /// daemon checks it, or with `machine` set, another of the owner's
    /// machines' (asked over the relay by this daemon).
    pub async fn diagnose_host(
        &self,
        machine: String,
    ) -> Result<cua_proto::env::v1::DiagnoseHostResponse> {
        use cua_proto::env::v1::host_spaces_service_client::HostSpacesServiceClient;
        Ok(HostSpacesServiceClient::new(self.channel.clone())
            .diagnose_host(cua_proto::env::v1::DiagnoseHostRequest { machine })
            .await
            .map_err(Self::map)?
            .into_inner())
    }

    /// `Doctor`.
    pub async fn doctor(&self) -> Result<pb::DoctorResponse> {
        Ok(self
            .runtime()
            .doctor(pb::DoctorRequest {})
            .await
            .map_err(Self::map)?
            .into_inner())
    }

    /// `PullImage`.
    pub async fn pull_image(&self, reference: &str) -> Result<pb::LocalImage> {
        self.runtime()
            .pull_image(pb::PullImageRequest {
                reference: reference.into(),
            })
            .await
            .map_err(Self::map)?
            .into_inner()
            .image
            .ok_or_else(|| Error::Internal("no image returned".into()))
    }

    /// `BuildImage`.
    pub async fn build_image(
        &self,
        spec_json: &str,
        base: &str,
        push: Option<String>,
    ) -> Result<String> {
        Ok(self
            .runtime()
            .build_image(pb::BuildImageRequest {
                spec_json: spec_json.into(),
                base: base.into(),
                push: push.unwrap_or_default(),
            })
            .await
            .map_err(Self::map)?
            .into_inner()
            .result)
    }

    /// `PushImage`.
    pub async fn push_image(&self, reference: &str, destination: &str) -> Result<String> {
        Ok(self
            .runtime()
            .push_image(pb::PushImageRequest {
                reference: reference.into(),
                destination: destination.into(),
            })
            .await
            .map_err(Self::map)?
            .into_inner()
            .digest)
    }

    /// `Setup`.
    pub async fn setup(
        &self,
        components: Vec<String>,
        dry_run: bool,
    ) -> Result<Vec<pb::SetupStep>> {
        Ok(self
            .runtime()
            .setup(pb::SetupRequest {
                components,
                dry_run,
            })
            .await
            .map_err(Self::map)?
            .into_inner()
            .steps)
    }

    fn sandbox_of(s: Option<pb::Sandbox>) -> Result<SandboxRecord> {
        s.as_ref()
            .map(info_from_pb)
            .ok_or_else(|| Error::Internal("daemon returned no sandbox".into()))
    }

    /// `CreateSandbox`.
    pub async fn create(&self, r: CreateRequest) -> Result<SandboxRecord> {
        let req = create_pb(r);
        let asked = req.network.clone();
        let r = self
            .sandboxes()
            .create_sandbox(req)
            .await
            .map_err(Self::map)?
            .into_inner();
        self.applied(&asked, r).await
    }

    /// The sandbox a create answered, once the daemon says it applied the
    /// guest network asked for (`CreateSandboxResponse.network`). A daemon
    /// that predates `network` never reads it and creates the sandbox with
    /// outbound network: that sandbox is deleted and the create refused,
    /// never handed back open.
    async fn applied(&self, asked: &str, r: pb::CreateSandboxResponse) -> Result<SandboxRecord> {
        let rec = Self::sandbox_of(r.sandbox)?;
        let none = cua_sandbox_core::NetworkMode::parse(asked)
            .is_ok_and(|n| n == cua_sandbox_core::NetworkMode::None);
        if !none || r.network == "none" {
            return Ok(rec);
        }
        let deleted = self.delete(&rec.name).await;
        let version = self
            .info()
            .await
            .map(|i| format!(" ({})", i.version))
            .unwrap_or_default();
        let made = match deleted {
            Ok(()) | Err(Error::NotFound(_)) => format!(
                "so the sandbox it made ({}) was deleted; update cua and restart its daemon",
                rec.name
            ),
            Err(e) => format!(
                "and the sandbox it made ({}) could NOT be deleted ({e}): it may still be running \
                 with outbound network. Delete it yourself, then update cua and restart its daemon",
                rec.name
            ),
        };
        Err(Error::CapabilityMissing(format!(
            "network none: the cua daemon{version} is too old to enforce it (the sandbox would \
             have outbound network), {made}"
        )))
    }

    /// `CreateSandboxStream`: [`DaemonClient::create`], passing what the
    /// create does (the image download with its bytes, the boot, the
    /// probes) to `progress` as it happens. A daemon that predates the
    /// stream gets a plain `CreateSandbox`, and `progress` hears nothing.
    pub async fn create_reporting(
        &self,
        r: CreateRequest,
        progress: cua_sandbox_core::progress::Sink,
    ) -> Result<SandboxRecord> {
        use pb::create_sandbox_stream_response::Event;
        let req = create_pb(r);
        let asked = req.network.clone();
        let mut stream = match self
            .sandboxes()
            .create_sandbox_stream(pb::CreateSandboxStreamRequest {
                create: Some(req.clone()),
            })
            .await
        {
            Ok(s) => s.into_inner(),
            Err(e) if e.code() == tonic::Code::Unimplemented => {
                let r = self
                    .sandboxes()
                    .create_sandbox(req)
                    .await
                    .map_err(Self::map)?
                    .into_inner();
                return self.applied(&asked, r).await;
            }
            Err(e) => return Err(Self::map(e)),
        };
        while let Some(msg) = stream.message().await.map_err(Self::map)? {
            match msg.event {
                Some(Event::Progress(p)) => {
                    if let Some(p) = progress_from_pb(&p) {
                        progress(&p);
                    }
                }
                Some(Event::Result(r)) => return self.applied(&asked, r).await,
                None => {}
            }
        }
        Err(Error::Internal(
            "the daemon ended the create stream without a result".into(),
        ))
    }
}

/// A streamed progress report, back as the runtime's (`None`: a phase this
/// build does not know).
pub fn progress_from_pb(
    p: &pb::CreateSpaceProgress,
) -> Option<cua_sandbox_core::progress::Progress> {
    use cua_sandbox_core::progress::{Phase, Progress, Transfer};
    let mut out = Progress::phase(Phase::parse(&p.phase)?).detail(p.detail.clone());
    if let Some(f) = p.fraction {
        out = out.fraction(f);
    }
    if let Some(done) = p.bytes_done {
        out = out.bytes(Transfer {
            done,
            total: p.bytes_total.unwrap_or(0),
            per_second: p.bytes_per_second,
        });
    }
    out.target = p.space.clone();
    Some(out)
}

/// A create as its `CreateSandboxRequest`. The deprecated fields still go
/// out for daemons that predate `location` / `kind` / `runtime`.
#[allow(deprecated)]
fn create_pb(r: CreateRequest) -> pb::CreateSandboxRequest {
    crate::convert::create_request_to_pb(r)
}

impl DaemonClient {
    /// `ConnectSandbox`.
    pub async fn connect(&self, name: &str) -> Result<SandboxRecord> {
        Self::sandbox_of(
            self.sandboxes()
                .connect_sandbox(pb::ConnectSandboxRequest { name: name.into() })
                .await
                .map_err(Self::map)?
                .into_inner()
                .sandbox,
        )
    }

    /// `GetSandbox`.
    pub async fn get(&self, name: &str) -> Result<SandboxRecord> {
        Self::sandbox_of(
            self.sandboxes()
                .get_sandbox(pb::GetSandboxRequest { name: name.into() })
                .await
                .map_err(Self::map)?
                .into_inner()
                .sandbox,
        )
    }

    /// `ListSandboxes`: the known sandboxes of `provider` (all when
    /// `None`).
    #[allow(deprecated)]
    pub async fn list_filtered(
        &self,
        provider: Option<ProviderKind>,
    ) -> Result<crate::runtime::Listing> {
        let r = self
            .sandboxes()
            .list_sandboxes(pb::ListSandboxesRequest {
                location: provider
                    .map(|p| crate::runtime::location_of(p).to_string())
                    .unwrap_or_default(),
                provider: provider
                    .map(|p| provider_to_pb(p) as i32)
                    .unwrap_or_default(),
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        Ok(crate::runtime::Listing {
            sandboxes: r.sandboxes.iter().map(info_from_pb).collect(),
            warnings: r.warnings,
        })
    }

    /// `ListSandboxes` of the known sandboxes only.
    pub async fn list(&self, provider: Option<ProviderKind>) -> Result<Vec<SandboxRecord>> {
        Ok(self.list_filtered(provider).await?.sandboxes)
    }

    /// `DeleteSandbox`.
    /// `CancelCreateSandbox`.
    pub async fn cancel_create(&self, name: &str) -> Result<Option<String>> {
        let r = self
            .sandboxes()
            .cancel_create_sandbox(pb::CancelCreateSandboxRequest { name: name.into() })
            .await
            .map_err(Self::map)?
            .into_inner();
        Ok(r.cancelled.then_some(r.message))
    }

    pub async fn delete(&self, name: &str) -> Result<()> {
        self.sandboxes()
            .delete_sandbox(pb::DeleteSandboxRequest { name: name.into() })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `CheckpointSandbox`.
    pub async fn checkpoint(&self, name: &str, checkpoint: &str) -> Result<pb::Checkpoint> {
        self.checkpoint_with(name, checkpoint, false).await
    }

    /// `CheckpointSandbox`, pinning the new checkpoint when `pin`.
    pub async fn checkpoint_with(
        &self,
        name: &str,
        checkpoint: &str,
        pin: bool,
    ) -> Result<pb::Checkpoint> {
        self.sandboxes()
            .checkpoint_sandbox(pb::CheckpointSandboxRequest {
                name: name.into(),
                checkpoint: checkpoint.into(),
                pin,
            })
            .await
            .map_err(Self::map)?
            .into_inner()
            .checkpoint
            .ok_or_else(|| Error::Internal("no checkpoint in the answer".into()))
    }

    /// `ForkSandbox`: `name`, started from a sandbox or a checkpoint.
    pub async fn fork(&self, source: &str, name: &str) -> Result<SandboxRecord> {
        Self::sandbox_of(
            self.sandboxes()
                .fork_sandbox(pb::ForkSandboxRequest {
                    source: source.into(),
                    name: name.into(),
                    labels: Default::default(),
                })
                .await
                .map_err(Self::map)?
                .into_inner()
                .sandbox,
        )
    }

    /// `ForkSandboxBatch`: the batch's events as they happen (the last is
    /// `done`).
    pub async fn fork_batch(
        &self,
        req: pb::ForkSandboxBatchRequest,
    ) -> Result<tonic::Streaming<pb::ForkSandboxBatchResponse>> {
        Ok(
            cua_proto::daemon::v1::fork_batch_service_client::ForkBatchServiceClient::new(
                self.channel.clone(),
            )
            .max_decoding_message_size(cua_spacesd_client::MAX_MESSAGE_BYTES)
            .fork_sandbox_batch(req)
            .await
            .map_err(Self::map)?
            .into_inner(),
        )
    }

    /// `HostSnapshotsService.PublishHostSnapshot` on this machine: uploads
    /// checkpoint `name` to `fallback`. Returns the bytes uploaded.
    pub async fn publish_checkpoint(
        &self,
        name: &str,
        fallback: cua_proto::env::v1::SnapshotFallback,
    ) -> Result<u64> {
        let mut s =
            cua_proto::env::v1::host_snapshots_service_client::HostSnapshotsServiceClient::new(
                self.channel.clone(),
            )
            .publish_host_snapshot(cua_proto::env::v1::PublishHostSnapshotRequest {
                name: name.into(),
                fallback: Some(fallback),
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        let mut done = 0;
        while let Some(m) = s.message().await.map_err(Self::map)? {
            if let Some(p) = m.progress {
                done = p.bytes_done;
            }
        }
        Ok(done)
    }

    /// `ListCheckpoints`.
    pub async fn checkpoints(&self) -> Result<Vec<pb::Checkpoint>> {
        Ok(self
            .sandboxes()
            .list_checkpoints(pb::ListCheckpointsRequest {})
            .await
            .map_err(Self::map)?
            .into_inner()
            .checkpoints)
    }

    /// `DeleteCheckpoint`.
    pub async fn delete_checkpoint(&self, name: &str) -> Result<()> {
        self.sandboxes()
            .delete_checkpoint(pb::DeleteCheckpointRequest { name: name.into() })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `PinCheckpoint`: pins or unpins a checkpoint.
    pub async fn pin_checkpoint(&self, name: &str, pinned: bool) -> Result<pb::Checkpoint> {
        self.sandboxes()
            .pin_checkpoint(pb::PinCheckpointRequest {
                name: name.into(),
                pinned,
            })
            .await
            .map_err(Self::map)?
            .into_inner()
            .checkpoint
            .ok_or_else(|| Error::Internal("no checkpoint in the answer".into()))
    }

    /// `PruneCheckpoints`: deletes every checkpoint that is not pinned;
    /// returns their names.
    pub async fn prune_checkpoints(&self) -> Result<Vec<String>> {
        Ok(self
            .sandboxes()
            .prune_checkpoints(pb::PruneCheckpointsRequest {})
            .await
            .map_err(Self::map)?
            .into_inner()
            .deleted)
    }

    /// `CreatePool`.
    pub async fn create_pool(
        &self,
        name: Option<&str>,
        spec: CreateRequest,
        min: u32,
        max: u32,
        idle: Option<std::time::Duration>,
    ) -> Result<crate::PoolInfo> {
        let r = self
            .pools()
            .create_pool(pb::CreatePoolRequest {
                name: name.unwrap_or_default().into(),
                spec: Some(crate::convert::create_request_to_pb(spec)),
                min,
                max,
                idle: idle.map(dur),
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        r.pool
            .map(crate::convert::pool_from_pb)
            .ok_or_else(|| Error::Internal("the daemon answered without the pool".into()))
    }

    /// `GetPool`.
    pub async fn get_pool(&self, name: &str) -> Result<crate::PoolInfo> {
        self.pools()
            .get_pool(pb::GetPoolRequest { name: name.into() })
            .await
            .map_err(Self::map)?
            .into_inner()
            .pool
            .map(crate::convert::pool_from_pb)
            .ok_or_else(|| Error::Internal("the daemon answered without the pool".into()))
    }

    /// `ListPools`.
    pub async fn list_pools(&self) -> Result<Vec<crate::PoolInfo>> {
        Ok(self
            .pools()
            .list_pools(pb::ListPoolsRequest {})
            .await
            .map_err(Self::map)?
            .into_inner()
            .pools
            .into_iter()
            .map(crate::convert::pool_from_pb)
            .collect())
    }

    /// `DeletePool`.
    pub async fn delete_pool(&self, name: &str) -> Result<bool> {
        Ok(self
            .pools()
            .delete_pool(pb::DeletePoolRequest { name: name.into() })
            .await
            .map_err(Self::map)?
            .into_inner()
            .deleted)
    }

    /// `SuspendSandbox`.
    pub async fn suspend(&self, name: &str) -> Result<()> {
        self.sandboxes()
            .suspend_sandbox(pb::SuspendSandboxRequest { name: name.into() })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `ResumeSandbox`.
    pub async fn resume(&self, name: &str) -> Result<()> {
        self.sandboxes()
            .resume_sandbox(pb::ResumeSandboxRequest { name: name.into() })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `RestartSandbox`.
    pub async fn restart(&self, name: &str) -> Result<()> {
        self.sandboxes()
            .restart_sandbox(pb::RestartSandboxRequest { name: name.into() })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `ResizeSandbox`.
    pub async fn resize(&self, name: &str, shape: &cua_vmm::Resize) -> Result<()> {
        self.sandboxes()
            .resize_sandbox(pb::ResizeSandboxRequest {
                name: name.into(),
                cpus: shape.cpus,
                memory_mb: shape.memory_mb,
                disk_gb: shape.disk_gb,
            })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `KeepAlive`.
    pub async fn keep_alive(&self, name: &str, d: Duration) -> Result<()> {
        self.sandboxes()
            .keep_alive(pb::KeepAliveRequest {
                name: name.into(),
                duration: Some(dur(d)),
                on_expire: String::new(),
            })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `KeepAlive` with `on_expire`: a local sandbox's lifetime and what
    /// ends it (`delete` or `suspend`).
    pub async fn set_lifetime(
        &self,
        name: &str,
        d: Duration,
        on_expire: cua_sandbox_core::LocalExpiry,
    ) -> Result<()> {
        self.sandboxes()
            .keep_alive(pb::KeepAliveRequest {
                name: name.into(),
                duration: Some(dur(d)),
                on_expire: on_expire.as_str().into(),
            })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `WaitReady`.
    pub async fn wait_ready(&self, name: &str, probes: &[Probe], timeout: Duration) -> Result<()> {
        self.sandboxes()
            .wait_ready(pb::WaitReadyRequest {
                name: name.into(),
                probes: probes.iter().map(probe_to_pb).collect(),
                timeout: Some(dur(timeout)),
            })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `GetServiceEndpoint`: the daemon's streaming passthrough for a
    /// sandbox service (URL and headers).
    pub async fn service_endpoint(
        &self,
        name: &str,
        service: &str,
    ) -> Result<cua_sandbox_core::ServiceEndpoint> {
        let r = self
            .sandboxes()
            .get_service_endpoint(pb::GetServiceEndpointRequest {
                name: name.into(),
                service: service.into(),
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        Ok(cua_sandbox_core::ServiceEndpoint {
            url: r.url,
            headers: r.headers.into_iter().map(|h| (h.name, h.value)).collect(),
        })
    }

    /// `ServiceRequest`.
    #[allow(clippy::too_many_arguments)]
    pub async fn service_request(
        &self,
        name: &str,
        service: &str,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<HttpResult> {
        let r = self
            .sandboxes()
            .service_request(pb::ServiceRequestRequest {
                name: name.into(),
                service: service.into(),
                method: method.into(),
                path: path.into(),
                body: body.unwrap_or_default(),
                timeout: Some(dur(timeout)),
                headers: headers
                    .iter()
                    .map(|(name, value)| pb::HttpHeader {
                        name: name.clone(),
                        value: value.clone(),
                    })
                    .collect(),
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        Ok(HttpResult {
            status: r.status as u16,
            headers: r.headers.into_iter().map(|h| (h.name, h.value)).collect(),
            body: r.body.to_vec(),
        })
    }

    /// `ForwardPort`.
    pub async fn forward(&self, name: &str, port: u16) -> Result<crate::ForwardInfo> {
        let r = self
            .sandboxes()
            .forward_port(pb::ForwardPortRequest {
                name: name.into(),
                port: port as u32,
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        let opt = |s: String| (!s.is_empty()).then_some(s);
        Ok(crate::ForwardInfo {
            id: r.forward_id,
            guest_port: r.guest_port as u16,
            local_addr: opt(r.local_addr),
            url: opt(r.url),
        })
    }

    /// `GetServiceUrl`.
    pub async fn service_url(&self, name: &str, service: &str) -> Result<String> {
        Ok(self
            .sandboxes()
            .get_service_url(pb::GetServiceUrlRequest {
                name: name.into(),
                service: service.into(),
            })
            .await
            .map_err(Self::map)?
            .into_inner()
            .url)
    }

    /// `CreatePublicUrl` for a sandbox service.
    pub async fn public_url(
        &self,
        name: &str,
        service: &str,
        ttl: Option<Duration>,
        label: Option<String>,
    ) -> Result<crate::shares::PublicUrl> {
        self.create_public_url(pb::CreatePublicUrlRequest {
            name: name.into(),
            service: service.into(),
            ttl: ttl.map(dur),
            label: label.unwrap_or_default(),
            upstream_url: String::new(),
        })
        .await
    }

    /// `CreatePublicUrl` for a loopback upstream (the daemon hosts it).
    pub async fn share(
        &self,
        upstream: &str,
        ttl: Duration,
        name: &str,
        service: &str,
    ) -> Result<crate::shares::PublicUrl> {
        self.create_public_url(pb::CreatePublicUrlRequest {
            name: name.into(),
            service: service.into(),
            ttl: Some(dur(ttl)),
            label: String::new(),
            upstream_url: upstream.into(),
        })
        .await
    }

    async fn create_public_url(
        &self,
        req: pb::CreatePublicUrlRequest,
    ) -> Result<crate::shares::PublicUrl> {
        let r = self
            .sandboxes()
            .create_public_url(req)
            .await
            .map_err(Self::map)?
            .into_inner()
            .public_url
            .ok_or_else(|| Error::Internal("daemon returned no public URL".into()))?;
        Ok(crate::convert::public_url_from_pb(&r))
    }

    /// `RevokePublicUrl`.
    pub async fn revoke_public_url(&self, name: &str, id: &str) -> Result<()> {
        self.sandboxes()
            .revoke_public_url(pb::RevokePublicUrlRequest {
                name: name.into(),
                id: id.into(),
            })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `CreateShare`: a link to a port, a Space port, a file or a folder.
    pub async fn create_share(
        &self,
        target: &crate::ShareTarget,
        access: crate::ShareAccess,
        ttl: Option<Duration>,
        name: Option<String>,
    ) -> Result<crate::ShareInfo> {
        let r = self
            .share_svc()
            .create_share(pb::CreateShareRequest {
                target: Some(target.to_pb()),
                access: access.to_pb(),
                ttl: ttl.map(dur),
                name: name.unwrap_or_default(),
                tcp: false,
                ..Default::default()
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        r.share
            .as_ref()
            .map(crate::ShareInfo::from_pb)
            .ok_or_else(|| Error::Internal("daemon returned no share".into()))
    }

    /// `CreateShare` for a public TCP share (a raw TCP service in a Space,
    /// such as a game server): the address people connect to, with a name
    /// they can type when `service` is a known one (`minecraft`). Inside a
    /// Space (this client on its spawn channel), a bare port is the Space's
    /// own. An experiment, off unless turned on.
    ///
    /// The route (`opts.route`) is picked per share unless asked: the
    /// Space's own cloud host, a share edge in a linked cloud, or Cua's
    /// relay. A share that needs the owner (an agent's, or the first share
    /// edge without `opts.consent`) comes back with `waiting` set.
    pub async fn create_tcp_share(
        &self,
        target: &crate::ShareTarget,
        ttl: Option<Duration>,
        name: Option<String>,
        opts: &crate::TcpShareOptions,
    ) -> Result<crate::ShareInfo> {
        let r = self
            .share_svc()
            .create_share(pb::CreateShareRequest {
                target: Some(target.to_pb()),
                access: crate::ShareAccess::Public.to_pb(),
                ttl: ttl.map(dur),
                name: name.unwrap_or_default(),
                tcp: true,
                service: opts.service.clone().unwrap_or_default(),
                route: opts.route.clone().unwrap_or_default(),
                allow: opts.allow.clone(),
                check_host: opts.check_host,
                consent: opts.consent,
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        r.share
            .as_ref()
            .map(crate::ShareInfo::from_pb)
            .ok_or_else(|| Error::Internal("daemon returned no share".into()))
    }

    /// `ApproveShare`: a waiting share goes live (`always`: its Space may
    /// share without asking from now on).
    pub async fn approve_share(&self, id: &str, always: bool) -> Result<crate::ShareInfo> {
        let r = self
            .share_svc()
            .approve_share(pb::ApproveShareRequest {
                id: id.into(),
                always,
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        r.share
            .as_ref()
            .map(crate::ShareInfo::from_pb)
            .ok_or_else(|| Error::Internal("daemon returned no share".into()))
    }

    /// `DenyShare`.
    pub async fn deny_share(&self, id: &str) -> Result<()> {
        self.share_svc()
            .deny_share(pb::DenyShareRequest { id: id.into() })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `GetShareSettings`.
    pub async fn share_settings(&self) -> Result<crate::ShareSettingsInfo> {
        let r = self
            .share_svc()
            .get_share_settings(pb::GetShareSettingsRequest {})
            .await
            .map_err(Self::map)?
            .into_inner();
        Ok(crate::ShareSettingsInfo {
            settings: crate::share_types::settings_from_pb(&r.settings.unwrap_or_default()),
            used_today: r.used_today,
            edge: (!r.edge_cloud.is_empty()).then_some((
                r.edge_cloud,
                r.edge_host,
                r.edge_monthly_usd,
            )),
        })
    }

    /// `SetShareSettings`.
    pub async fn set_share_settings(
        &self,
        s: &cua_share::route::ShareSettings,
    ) -> Result<cua_share::route::ShareSettings> {
        let r = self
            .share_svc()
            .set_share_settings(pb::SetShareSettingsRequest {
                settings: Some(crate::share_types::settings_to_pb(s)),
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        Ok(crate::share_types::settings_from_pb(
            &r.settings.unwrap_or_default(),
        ))
    }

    /// `RemoveShareEdge`: the ids of the shares that ended with it.
    pub async fn remove_share_edge(&self) -> Result<Vec<String>> {
        Ok(self
            .share_svc()
            .remove_share_edge(pb::RemoveShareEdgeRequest {})
            .await
            .map_err(Self::map)?
            .into_inner()
            .stopped)
    }

    /// `ListShares`.
    pub async fn list_shares(&self) -> Result<Vec<crate::ShareInfo>> {
        let r = self
            .share_svc()
            .list_shares(pb::ListSharesRequest {})
            .await
            .map_err(Self::map)?
            .into_inner();
        Ok(r.shares.iter().map(crate::ShareInfo::from_pb).collect())
    }

    /// `StopShare` for one share (id or name), or all of them.
    pub async fn stop_share(&self, id: Option<&str>, all: bool) -> Result<Vec<String>> {
        Ok(self
            .share_svc()
            .stop_share(pb::StopShareRequest {
                id: id.unwrap_or_default().into(),
                all,
            })
            .await
            .map_err(Self::map)?
            .into_inner()
            .stopped)
    }

    /// `CheckShare`: opens the link once, as its owner.
    pub async fn check_share(&self, id: &str, path: Option<&str>) -> Result<crate::ShareCheck> {
        let r = self
            .share_svc()
            .check_share(pb::CheckShareRequest {
                id: id.into(),
                path: path.unwrap_or_default().into(),
            })
            .await
            .map_err(Self::map)?
            .into_inner();
        Ok(crate::ShareCheck {
            status: r.status as u16,
            ok: r.ok,
            via: r.via,
            detail: r.detail,
        })
    }

    /// `CloseForward`.
    pub async fn close_forward(&self, id: &str) -> Result<()> {
        self.sandboxes()
            .close_forward(pb::CloseForwardRequest {
                forward_id: id.into(),
            })
            .await
            .map_err(Self::map)?;
        Ok(())
    }

    /// `GetEnvEndpoint`.
    pub async fn env_endpoint(
        &self,
        name: &str,
        probe_timeout: Option<Duration>,
    ) -> Result<pb::GetEnvEndpointResponse> {
        Ok(self
            .sandboxes()
            .get_env_endpoint(pb::GetEnvEndpointRequest {
                name: name.into(),
                probe_timeout: probe_timeout.map(dur),
            })
            .await
            .map_err(Self::map)?
            .into_inner())
    }
}

/// Maps a status of a daemon call. A connect that fails because nothing
/// listens (a refused or missing socket or port) is
/// [`Error::DaemonNotRunning`], never a raw transport error; other
/// failures before any response stay [`Error::Transport`].
pub fn status_error(e: tonic::Status) -> Error {
    if e.code() == tonic::Code::Unavailable && e.details().is_empty() {
        if refused(&e) {
            return Error::DaemonNotRunning(crate::DAEMON_NOT_RUNNING.into());
        }
        if lost(&e) {
            return Error::DaemonNotRunning(crate::DAEMON_LOST.into());
        }
        return Error::Transport(format!("cannot reach the cua daemon: {}", e.message()));
    }
    if lost(&e) {
        return Error::DaemonNotRunning(crate::DAEMON_LOST.into());
    }
    Error::from_status(&e)
}

/// Whether a status is the connection to the daemon breaking mid-call
/// (tonic's "transport error", an h2 or hyper failure, a reset or a closed
/// pipe), not an error the daemon answered with.
fn lost(e: &tonic::Status) -> bool {
    use std::io::ErrorKind as K;
    use tonic::Code;
    if !e.details().is_empty()
        || !matches!(
            e.code(),
            Code::Unknown | Code::Internal | Code::Unavailable | Code::Cancelled
        )
    {
        return false;
    }
    let m = e.message();
    if m == "transport error"
        || m.starts_with("h2 protocol error")
        || m.contains("connection closed")
    {
        return true;
    }
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(err) = src {
        if let Some(io) = err.downcast_ref::<std::io::Error>()
            && matches!(
                io.kind(),
                K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe | K::UnexpectedEof
            )
        {
            return true;
        }
        src = err.source();
    }
    false
}

/// The daemon being started ([`crate::starting_pid`]) when none accepts
/// connections yet: waits (bounded by `budget`) until it does. `Ok(None)`
/// when no daemon runs or starts; `Err` when one is still starting after
/// `budget`, so the caller neither runs a runtime of its own meanwhile nor
/// hangs.
pub fn wait_for_starting(budget: Duration) -> Result<Option<DaemonAddress>> {
    if let Some(a) = live_address() {
        return Ok(Some(a));
    }
    let Some(pid) = crate::starting_pid() else {
        return Ok(None);
    };
    let deadline = std::time::Instant::now() + budget;
    loop {
        if let Some(a) = live_address() {
            return Ok(Some(a));
        }
        if crate::starting_pid().is_none() {
            // It finished (or gave up) between two looks.
            return Ok(live_address());
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::Timeout(format!(
                "the cua daemon (pid {pid}) is still starting after {} s; try again in a moment",
                budget.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether a status carries a connect failure because nothing listens.
fn refused(e: &tonic::Status) -> bool {
    use std::io::ErrorKind as K;
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(err) = src {
        if let Some(io) = err.downcast_ref::<std::io::Error>()
            && matches!(
                io.kind(),
                K::ConnectionRefused | K::NotFound | K::AddrNotAvailable
            )
        {
            return true;
        }
        src = err.source();
    }
    false
}

/// The spawn channel of the Space this process runs in, when it has one:
/// `CUA_SPAWN` and `CUA_SPAWN_TOKEN_FILE` (set for processes started after
/// the channel), else the files cua-spacesd keeps
/// ([`cua_proto::metadata::spawn_dirs`]). Through it, `cua` and the SDKs
/// in a Space make and manage the Space's own children; nothing else.
pub fn spawn_channel() -> Option<DaemonAddress> {
    use cua_proto::metadata as m;
    let read = |p: &std::path::Path| {
        std::fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    if let (Some(url), Some(file)) = (
        std::env::var(m::ENV_SPAWN).ok().filter(|v| !v.is_empty()),
        std::env::var_os(m::ENV_SPAWN_TOKEN_FILE),
    ) && let Some(token) = read(std::path::Path::new(&file))
    {
        return Some(DaemonAddress::Url { url, token });
    }
    #[cfg(unix)]
    // SAFETY: getuid has no preconditions.
    let uid = Some(unsafe { libc::getuid() });
    #[cfg(not(unix))]
    let uid = None;
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    m::spawn_dirs(uid, xdg.as_deref(), &std::env::temp_dir())
        .into_iter()
        .filter(|dir| ours_alone(dir, uid))
        .find_map(|dir| {
            let url = read(&dir.join(m::SPAWN_ADDRESS_FILE))?;
            let token = read(&dir.join(m::SPAWN_TOKEN_FILE))?;
            Some(DaemonAddress::Url { url, token })
        })
}

/// Whether nobody but this user (or root) can have put `dir` and what is in
/// it there. Some of the spawn directories are in shared places (`/dev/shm`,
/// `/tmp`) under a name anyone can guess: without this, another user of the
/// computer could name their own server there, and get every create this user
/// sends, credentials included.
#[cfg(unix)]
fn ours_alone(dir: &std::path::Path, uid: Option<u32>) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let private = |m: &std::fs::Metadata| m.is_dir() && m.mode() & 0o022 == 0;
    // Not followed: a link in a shared place is anyone's.
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    private(&meta)
        && (meta.uid() == 0
            || Some(meta.uid()) == uid
            // `/run/cua` of a driver that is another user: only root could
            // have let it be made there.
            || dir
                .parent()
                .and_then(|p| std::fs::symlink_metadata(p).ok())
                .is_some_and(|p| private(&p) && p.uid() == 0))
}

/// Windows keeps them in the user's own temp directory.
#[cfg(not(unix))]
fn ours_alone(_: &std::path::Path, _: Option<u32>) -> bool {
    true
}

/// The address of the daemon this machine runs when one accepts
/// connections: the discovery file (`~/.cua/daemon.json`), else the
/// default socket. A discovery file left by a daemon that exited is
/// removed with its socket ([`crate::live_discovery`]); `None` means no
/// daemon runs.
pub fn live_address() -> Option<DaemonAddress> {
    if let Some(d) = crate::live_discovery(&crate::default_discovery_path()) {
        #[cfg(unix)]
        if let Some(s) = d.socket_path {
            return Some(DaemonAddress::Socket(PathBuf::from(s)));
        }
        if let (Some(url), Some(token)) = (d.loopback_url, d.token) {
            return Some(DaemonAddress::Url { url, token });
        }
        return None;
    }
    #[cfg(unix)]
    {
        let s = crate::default_socket_path();
        if crate::socket_listening(&s) {
            return Some(DaemonAddress::Socket(s));
        }
    }
    None
}

/// A client of the daemon this machine already runs, after checking it
/// answers; [`Error::DaemonNotRunning`] when none does. No process is
/// started.
pub async fn existing_daemon() -> Result<DaemonClient> {
    let addr =
        live_address().ok_or_else(|| Error::DaemonNotRunning(crate::DAEMON_NOT_RUNNING.into()))?;
    let c = DaemonClient::new(addr)?;
    tokio::time::timeout(Duration::from_secs(5), c.info())
        .await
        .map_err(|_| Error::Transport("the cua daemon did not answer".into()))??;
    Ok(c)
}

/// [`existing_daemon`], but a daemon that is recorded as running and does
/// not answer yet (busy with a burst of creates, answering after 5 s) is
/// waited for up to `patience` instead of being taken for absent: an
/// absent daemon is started, and a CLI lookup that fails there turned a
/// busy daemon into "no cua daemon is running".
pub async fn existing_daemon_patient(patience: Duration) -> Result<DaemonClient> {
    let deadline = tokio::time::Instant::now() + patience;
    loop {
        match existing_daemon().await {
            Ok(c) => return Ok(c),
            // Nothing recorded as running: the caller starts one.
            Err(e) if live_address().is_none() => return Err(e),
            Err(e) if tokio::time::Instant::now() >= deadline => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

/// The `cua` CLI used to start a daemon: `CUA_BIN`, else this executable
/// when it is the CLI, else `cua` on `PATH`.
pub fn cua_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CUA_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    if let Ok(me) = std::env::current_exe()
        && me.file_stem().is_some_and(|s| s == "cua")
    {
        return Some(me);
    }
    let exe = if cfg!(windows) { "cua.exe" } else { "cua" };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(exe))
        .find(|p| p.is_file())
}

/// Whether a daemon reporting `running` is older than a client at `ours`.
/// Unparsable versions are never called outdated.
pub fn daemon_is_outdated(running: &str, ours: &str) -> bool {
    matches!((version_key(running), version_key(ours)), (Some(r), Some(o)) if r < o)
}

/// What [`ensure_daemon`] does with a running daemon older than itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutdatedDaemon {
    /// Keep using it and say how to replace it.
    Warn,
    /// Stop it and start this version (`CUA_DAEMON_RESTART_OUTDATED=1`).
    Restart,
}

fn outdated_daemon_policy(value: Option<&str>) -> OutdatedDaemon {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if matches!(v.as_str(), "1" | "true" | "on" | "yes") => OutdatedDaemon::Restart,
        _ => OutdatedDaemon::Warn,
    }
}

/// Whether this process runs inside a Space (its cua-spacesd sets `CUA_SPACE`).
pub fn inside_space() -> bool {
    std::env::var(cua_proto::metadata::ENV_SPACE)
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

/// Whether `discovery` records a live daemon process (not merely a dead pid or
/// a reused pid of an unrelated program whose socket refuses connections).
pub fn discovery_is_live_daemon(d: &Discovery) -> bool {
    if !crate::pid_alive(d.pid) {
        return false;
    }
    #[cfg(unix)]
    {
        d.listening() || crate::is_daemon_process(d.pid)
    }
    #[cfg(not(unix))]
    {
        d.listening()
    }
}

/// Converts a [`Discovery`] entry into its [`DaemonAddress`].
fn discovery_address(d: &Discovery) -> Option<DaemonAddress> {
    #[cfg(unix)]
    if let Some(s) = &d.socket_path {
        return Some(DaemonAddress::Socket(PathBuf::from(s)));
    }
    if let (Some(url), Some(token)) = (&d.loopback_url, &d.token) {
        return Some(DaemonAddress::Url {
            url: url.clone(),
            token: token.clone(),
        });
    }
    None
}

/// Asks the daemon at `discovery` (`pid`) to stop and waits (bounded by `wait`)
/// until it has exited, released `daemon.lock`, and stopped listening. A cua
/// daemon still running after `wait` is ended on Unix (`SIGTERM`, then
/// `SIGKILL`). Returns `Ok(true)` when it had to be force-terminated,
/// `Ok(false)` when it exited on its own.
pub async fn stop_and_confirm_exit(
    discovery: &std::path::Path,
    pid: u32,
    wait: Duration,
) -> Result<bool> {
    if !wait.is_zero()
        && let Some(d) = Discovery::read(discovery)
        && d.pid == pid
        && let Some(addr) = discovery_address(&d)
        && let Ok(client) = DaemonClient::new(addr)
        && let Ok(Ok(info)) = tokio::time::timeout(Duration::from_secs(5), client.info()).await
        && info.pid == pid
    {
        let _ = tokio::time::timeout(Duration::from_secs(5), client.shutdown()).await;
    }
    let lock_path = discovery.parent().map(|d| d.join("daemon.lock"));
    let lock_free_of = || {
        lock_path
            .as_deref()
            .is_none_or(|p| crate::InstanceLock::holder(p).is_none_or(|h| h.pid != Some(pid)))
    };
    let target_still_listening =
        || Discovery::read(discovery).is_some_and(|d| d.pid == pid && d.listening());
    let tick = Duration::from_millis(100);
    let steps = (wait.as_millis() / tick.as_millis()).max(1);
    for step in 0..steps {
        // Removing discovery and closing listeners does not prove process exit;
        // once the process is dead (or zombie), its lock is free, and the
        // discovery entry no longer names a live listener for `pid`, the target
        // is gone (even if a replacement daemon already started under a new pid).
        if !crate::pid_alive(pid) && lock_free_of() && !target_still_listening() {
            return Ok(false);
        }
        if step + 1 < steps {
            tokio::time::sleep(tick).await;
        }
    }
    #[cfg(unix)]
    {
        const TERMINATE_WAIT: Duration = Duration::from_secs(3);
        let ended =
            tokio::task::spawn_blocking(move || crate::terminate_daemon(pid, TERMINATE_WAIT))
                .await
                .unwrap_or(false);
        if ended {
            // Confirm exit, lock release and no remaining listener for `pid`
            // before the caller spawns a replacement.
            let settle = tokio::time::Instant::now() + Duration::from_millis(500);
            while (!lock_free_of() || target_still_listening())
                && tokio::time::Instant::now() < settle
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            if !crate::pid_alive(pid) && lock_free_of() && !target_still_listening() {
                return Ok(true);
            }
        }
    }
    Err(Error::Timeout(format!(
        "the running cua daemon (pid {pid}) did not stop within {} s",
        wait.as_secs()
    )))
}

fn daemon_in_transition(discovery_path: &std::path::Path, lock_path: &std::path::Path) -> bool {
    crate::InstanceLock::holder(lock_path).is_some()
        || Discovery::read(discovery_path).is_some_and(|d| discovery_is_live_daemon(&d))
}

fn discovery_or_sibling_listening(discovery_path: &std::path::Path) -> bool {
    if Discovery::read(discovery_path).is_some_and(|d| d.listening()) {
        return true;
    }
    #[cfg(unix)]
    if discovery_path
        .parent()
        .is_some_and(|dir| crate::socket_listening(&dir.join("cua.sock")))
    {
        return true;
    }
    false
}

/// Waits up to `budget` for a daemon holding `lock_path` or named as live in
/// `discovery_path` to either start listening or finish exiting.
async fn wait_for_daemon_transition(
    discovery_path: &std::path::Path,
    lock_path: &std::path::Path,
    budget: Duration,
) {
    let deadline = tokio::time::Instant::now() + budget;
    while tokio::time::Instant::now() < deadline {
        if discovery_or_sibling_listening(discovery_path)
            || !daemon_in_transition(discovery_path, lock_path)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn unresponsive_daemon_error(
    discovery_path: &std::path::Path,
    lock_path: &std::path::Path,
) -> Option<Error> {
    if let Some(d) = Discovery::read(discovery_path).filter(discovery_is_live_daemon) {
        return Some(Error::Timeout(format!(
            "the cua daemon (pid {}) is running but did not answer",
            d.pid
        )));
    }
    if let Some(held) = crate::InstanceLock::holder(lock_path) {
        return Some(Error::Timeout(format!(
            "the cua daemon is still busy ({held})"
        )));
    }
    None
}

/// The running daemon, or one started now with `cua daemon start` (the
/// CLI from [`cua_binary`]). `CUA_DAEMON_AUTOSTART=0` turns starting off.
///
/// A running daemon older than this client (after an upgrade) keeps serving
/// with a one-time warning, since stopping it would end the sandboxes and
/// sessions it hosts for other clients. `CUA_DAEMON_RESTART_OUTDATED=1`
/// stops it and starts this version instead.
pub async fn ensure_daemon() -> Result<DaemonClient> {
    // Inside a Space with children on, the daemon is its spawn channel: the
    // one the Space's own children (and pool runs) go through. There is no
    // other daemon to find, and none to start, in a Space.
    if let Some(addr) = spawn_channel() {
        return DaemonClient::new(addr);
    }
    // A Space with no children channel has no daemon to use either: one it
    // started itself would run Spaces under no parent's rules (its tree,
    // network and budget). The scoped channel is the only way in.
    if inside_space() {
        return Err(Error::Unsupported(
            "this Space cannot make or manage Spaces: its owner has not given it children, and a              Space does not start or reach a cua daemon of its own"
                .into(),
        ));
    }
    // A daemon that is starting is waited for (bounded), matching `open()` in
    // `cua-cli`, rather than immediately probing and racing a duplicate launch.
    if live_address().is_none() {
        tokio::task::spawn_blocking(|| wait_for_starting(Duration::from_secs(30)))
            .await
            .map_err(|e| Error::Internal(e.to_string()))??;
    }
    let discovery_path = crate::default_discovery_path();
    let lock_path = crate::InstanceLock::path();
    for pass in 0..2 {
        match existing_daemon_patient(Duration::from_secs(30)).await {
            Ok(c) => {
                let info = tokio::time::timeout(Duration::from_secs(5), c.info())
                    .await
                    .map_err(|_| Error::Transport("the cua daemon did not answer".into()))??;
                let running = info.version;
                if !daemon_is_outdated(&running, crate::VERSION) {
                    return Ok(c);
                }
                let policy = outdated_daemon_policy(
                    std::env::var("CUA_DAEMON_RESTART_OUTDATED").ok().as_deref(),
                );
                if policy == OutdatedDaemon::Warn {
                    static WARNED: std::sync::Once = std::sync::Once::new();
                    WARNED.call_once(|| {
                        tracing::warn!(running = %running, ours = crate::VERSION, "the cua daemon is outdated");
                        eprintln!(
                            "cua: the running cua daemon is {running}, older than this cua {ours}. \
                             Run `cua daemon stop` (the next command starts {ours}), or set \
                             CUA_DAEMON_RESTART_OUTDATED=1 to replace it automatically.",
                            ours = crate::VERSION
                        );
                    });
                    return Ok(c);
                }
                tracing::info!(
                    pid = info.pid,
                    running = %running,
                    ours = crate::VERSION,
                    "replacing the outdated cua daemon"
                );
                stop_and_confirm_exit(&discovery_path, info.pid, Duration::from_secs(30)).await?;
                break;
            }
            Err(e) if live_address().is_some() => {
                return Err(match e {
                    Error::DaemonNotRunning(_) => {
                        Error::Transport("the cua daemon is running but did not answer".into())
                    }
                    other => other,
                });
            }
            // Wait boundedly when a daemon is in a normal startup (holding
            // `daemon.lock` before binding `cua.sock`) or shutdown (holding
            // `daemon.lock` while unmounting volumes after closing its socket)
            // transition, or transiently not accepting with a live discovery.
            Err(_) if pass == 0 && daemon_in_transition(&discovery_path, &lock_path) => {
                wait_for_daemon_transition(&discovery_path, &lock_path, Duration::from_secs(35))
                    .await;
                if live_address().is_some() {
                    continue;
                }
                if let Some(err) = unresponsive_daemon_error(&discovery_path, &lock_path) {
                    return Err(err);
                }
                break;
            }
            Err(_) => {
                if let Some(err) = unresponsive_daemon_error(&discovery_path, &lock_path) {
                    return Err(err);
                }
                break;
            }
        }
    }
    let off = std::env::var("CUA_DAEMON_AUTOSTART")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        })
        .unwrap_or(false);
    if off {
        return Err(Error::Unsupported(
            "no cua daemon is running and CUA_DAEMON_AUTOSTART=0".into(),
        ));
    }
    let bin = cua_binary().ok_or_else(|| {
        Error::Unsupported(
            "no cua daemon is running and the `cua` CLI was not found (set CUA_BIN or run \
             `cua daemon start`)"
                .into(),
        )
    })?;
    // `cua daemon start` forks the daemon and returns once it is reachable.
    // `kill_on_drop` ensures a timed-out launcher is not left running behind.
    let status = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::new(&bin)
            .args(["daemon", "start"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .map_err(|_| Error::Timeout("`cua daemon start` did not return within 20 s".into()))?
    .map_err(|e| Error::Internal(format!("{}: {e}", bin.display())))?;
    if !status.success() {
        return Err(Error::Internal(format!(
            "`{} daemon start` failed ({status})",
            bin.display()
        )));
    }
    existing_daemon().await
}

#[cfg(test)]
mod address_tests {
    use super::DaemonAddress;

    #[test]
    fn debug_never_shows_the_token() {
        let address = DaemonAddress::Url {
            url: "http://127.0.0.1:4100".into(),
            token: "tok-1234".into(),
        };
        let shown = format!("{address:?}");
        assert!(shown.contains("http://127.0.0.1:4100"), "{shown}");
        assert!(!shown.contains("tok-1234"), "{shown}");
    }
}

#[cfg(test)]
mod outdated_daemon_tests {
    use super::{OutdatedDaemon, daemon_is_outdated, outdated_daemon_policy};

    #[test]
    fn older_daemons_are_outdated() {
        assert!(daemon_is_outdated("0.2.0", "0.3.0"));
        assert!(daemon_is_outdated("0.2.9", "0.2.10"));
        assert!(daemon_is_outdated("0.3.0-rc.1", "0.3.0"));
        assert!(daemon_is_outdated("v1.0.0", "1.0.1"));
    }

    #[test]
    fn same_newer_or_unknown_daemons_are_not_outdated() {
        assert!(!daemon_is_outdated("0.3.0", "0.3.0"));
        assert!(!daemon_is_outdated("0.4.0", "0.3.0"));
        assert!(!daemon_is_outdated("0.3.0", "0.3.0-rc.1"));
        assert!(!daemon_is_outdated("", "0.3.0"));
        assert!(!daemon_is_outdated("dev", "0.3.0"));
        assert!(!daemon_is_outdated("0.3", "0.3.1"));
    }

    #[test]
    fn restart_is_opt_in() {
        assert_eq!(outdated_daemon_policy(None), OutdatedDaemon::Warn);
        assert_eq!(outdated_daemon_policy(Some("0")), OutdatedDaemon::Warn);
        assert_eq!(outdated_daemon_policy(Some("")), OutdatedDaemon::Warn);
        assert_eq!(outdated_daemon_policy(Some("1")), OutdatedDaemon::Restart);
        assert_eq!(
            outdated_daemon_policy(Some(" TRUE ")),
            OutdatedDaemon::Restart
        );
    }
}

#[cfg(test)]
mod status_error_tests {
    use super::status_error;
    use crate::Error;
    use tonic::{Code, Status};

    #[test]
    fn a_daemon_lost_mid_call_reads_as_what_to_do() {
        for s in [
            Status::new(Code::Internal, "transport error"),
            Status::new(Code::Unknown, "transport error"),
            Status::new(
                Code::Unknown,
                "h2 protocol error: error reading a body from connection",
            ),
            Status::new(
                Code::Unavailable,
                "connection closed before message completed",
            ),
        ] {
            match status_error(s.clone()) {
                Error::DaemonNotRunning(m) => {
                    assert_eq!(m, crate::DAEMON_LOST, "{s:?}");
                    assert!(m.contains("cua daemon start"));
                }
                other => panic!("{s:?} -> {other:?}"),
            }
        }
    }

    #[test]
    fn errors_the_daemon_answers_with_pass_through() {
        let e = status_error(Status::new(Code::Internal, "disk full"));
        assert!(!matches!(e, Error::DaemonNotRunning(_)), "{e:?}");
        assert!(e.to_string().contains("disk full"), "{e}");
        let e = status_error(Status::new(Code::NotFound, "transport error"));
        assert!(!matches!(e, Error::DaemonNotRunning(_)), "{e:?}");
    }
}

#[cfg(all(test, unix))]
mod takeover_tests {
    use super::{
        daemon_in_transition, stop_and_confirm_exit, unresponsive_daemon_error,
        wait_for_daemon_transition,
    };
    use crate::{Discovery, Error, InstanceLock};
    use std::time::{Duration, Instant};

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[tokio::test]
    async fn stop_and_confirm_exit_ignores_replacement_daemon_in_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("cua.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let discovery = dir.path().join("daemon.json");
        let old_pid = dead_pid();
        Discovery {
            pid: std::process::id(),
            socket_path: Some(sock.display().to_string()),
            loopback_url: None,
            token: Some("new-tok".into()),
            version: "1.0.0".into(),
        }
        .write(&discovery)
        .unwrap();

        let started = Instant::now();
        let forced = stop_and_confirm_exit(&discovery, old_pid, Duration::from_secs(5))
            .await
            .expect("old pid already exited; replacement must not block");
        assert!(!forced);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn stop_and_confirm_exit_treats_zombie_as_exited() {
        let dir = tempfile::tempdir().unwrap();
        let discovery = dir.path().join("daemon.json");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !crate::is_zombie(pid) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(crate::is_zombie(pid));

        let started = Instant::now();
        let forced = stop_and_confirm_exit(&discovery, pid, Duration::from_secs(5))
            .await
            .expect("zombie process must count as exited");
        assert!(!forced);
        assert!(started.elapsed() < Duration::from_secs(1));
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn wait_for_daemon_transition_waits_for_lock_release_or_listener() {
        let dir = tempfile::tempdir().unwrap();
        let discovery = dir.path().join("daemon.json");
        let lock_path = dir.path().join("daemon.lock");
        let lock = InstanceLock::acquire(&lock_path, Duration::ZERO).unwrap();
        assert!(daemon_in_transition(&discovery, &lock_path));
        // While held, the error reported after timeout is Timeout, never DaemonNotRunning.
        assert!(matches!(
            unresponsive_daemon_error(&discovery, &lock_path),
            Some(Error::Timeout(_))
        ));

        let dropper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(lock);
        });
        let started = Instant::now();
        wait_for_daemon_transition(&discovery, &lock_path, Duration::from_secs(5)).await;
        dropper.await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!daemon_in_transition(&discovery, &lock_path));

        // Returns promptly when the socket becomes listening while the lock is held.
        let _lock2 = InstanceLock::acquire(&lock_path, Duration::ZERO).unwrap();
        let sock = dir.path().join("cua.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let started = Instant::now();
        wait_for_daemon_transition(&discovery, &lock_path, Duration::from_secs(5)).await;
        assert!(started.elapsed() < Duration::from_millis(500));
    }
}

#[cfg(test)]
mod watch_tests {
    use super::{DaemonAddress, DaemonClient, url_host_port};
    use crate::Error;
    use std::time::Duration;

    #[test]
    fn url_host_port_parses_ipv4_ipv6_and_domain_and_rejects_https() {
        assert_eq!(
            url_host_port("http://127.0.0.1:4123").unwrap(),
            ("127.0.0.1".into(), 4123)
        );
        assert_eq!(
            url_host_port("http://[::1]:4123").unwrap(),
            ("::1".into(), 4123)
        );
        assert_eq!(
            url_host_port("http://localhost").unwrap(),
            ("localhost".into(), 80)
        );
        assert!(matches!(
            url_host_port("https://127.0.0.1:4123"),
            Err(Error::Unsupported(_))
        ));
    }

    #[tokio::test]
    async fn connect_watched_times_out_when_peer_does_not_answer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let err = DaemonClient::connect_watched_with(
            DaemonAddress::Url {
                url: format!("http://{addr}"),
                token: "tok".into(),
            },
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_millis(150),
        )
        .await
        .unwrap_err();
        accept.abort();
        assert!(matches!(err, Error::Transport(_)), "{err:?}");
    }
}

#[cfg(all(test, unix))]
mod spawn_dir_tests {
    use super::ours_alone;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn a_spawn_directory_somebody_else_could_have_made_is_not_read() {
        // SAFETY: getuid has no preconditions.
        let me = unsafe { libc::getuid() };
        let shared = tempfile::tempdir().unwrap();
        let dir = shared.path().join("cua-spawn-1");
        std::fs::create_dir(&dir).unwrap();
        let mode = |p: &std::path::Path, m| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        };
        mode(&dir, 0o700);
        assert!(ours_alone(&dir, Some(me)));
        if me != 0 {
            assert!(!ours_alone(&dir, Some(me + 1)), "another user's");
        }
        let link = shared.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(!ours_alone(&link, Some(me)), "a link");
        mode(&dir, 0o777);
        assert!(!ours_alone(&dir, Some(me)), "anyone writes in it");
        assert!(!ours_alone(&shared.path().join("none"), Some(me)));
    }
}
