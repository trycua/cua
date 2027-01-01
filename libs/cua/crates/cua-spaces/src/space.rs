//! A connected Space: the services it declares, a spacesd client plus the
//! capabilities it reported (when the image runs cua-spacesd), and the gate
//! every spacesd primitive goes through.

use crate::error::{Error, Result};
use crate::id::{Provider, SpaceId};
use cua_sandbox_core::{McpClient, McpConfig, ServiceEndpoint};
use cua_spacesd_client::{SpacesdClient, pb};
use std::collections::BTreeMap;
use std::sync::Arc;
#[cfg(any(
    feature = "spaces-hotspot",
    feature = "spaces-volume",
    feature = "spaces-spawn"
))]
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, protocol::WebSocketConfig};

/// The spacesd pseudo-feature every spacesd primitive needs; a Space
/// without cua-spacesd reports it missing.
pub const SPACESD_FEATURE: &str = "spacesd";

/// The cua-spacesd release to ask for when a driver does not report a
/// feature the client requires: every published release from this one on
/// reports it. (Some older builds report it too; one that does not report
/// it at all predates it.) `None` for a feature without a known floor.
pub fn spacesd_floor(feature: &str) -> Option<&'static str> {
    match feature {
        // `SystemService.AttachRelay`: sharing a Space, `relay_register`,
        // and every Space a host provides.
        "relay_attach" => Some("0.2.2"),
        _ => None,
    }
}

/// Whether the cua-spacesd version `version` is older than `floor`
/// (`x.y.z`, a pre-release suffix ignored). An empty or unparseable
/// version counts as older: a driver that does not say is not newer.
pub fn spacesd_older_than(version: &str, floor: &str) -> bool {
    fn parse(v: &str) -> Option<(u64, u64, u64)> {
        let v = v.trim().trim_start_matches('v');
        let core = v.split(['-', '+']).next()?;
        let mut it = core.split('.').map(|p| p.parse::<u64>().ok());
        let t = (it.next()??, it.next()??, it.next()??);
        it.next().is_none().then_some(t)
    }
    match (parse(version), parse(floor)) {
        (Some(v), Some(f)) => v < f,
        (None, Some(_)) => true,
        _ => false,
    }
}

/// The limitation text for a feature a cua-spacesd of `version` does not
/// report at all: names the release to update to when the feature has a
/// floor this version is older than.
pub fn unreported_feature_limitation(version: &str, feature: &str) -> String {
    let shown = if version.trim().is_empty() {
        "of an unknown version"
    } else {
        version
    };
    match spacesd_floor(feature) {
        Some(floor) if spacesd_older_than(version, floor) => format!(
            "its cua-spacesd {shown} is too old: cua-spacesd {floor} and newer report \
             `{feature}`; update the Space's image (or its cua-spacesd) to one that ships \
             cua-spacesd {floor} or newer"
        ),
        _ => format!("cua-spacesd {shown} does not report this feature"),
    }
}

/// How a declared service is reached.
// One value per declared service of a Space, never in a hot path: boxing the
// sandbox variant would only move the size difference to the next variant.
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub enum ServiceSource {
    /// A sandbox service (local loopback or any other sandbox route).
    Sandbox(Box<cua_sandbox_core::Service>),
    /// A fixed URL and headers (a Space added by its MCP URL).
    Url(ServiceEndpoint),
    /// Asked for each time a connection opens: a `cua daemon` passthrough,
    /// whose credential ends when the Space stops.
    Issued(IssueEndpoint),
}

/// Says where a service is now ([`ServiceSource::Issued`]).
pub type IssueEndpoint = Arc<
    dyn Fn() -> futures_util::future::BoxFuture<'static, Result<ServiceEndpoint>> + Send + Sync,
>;

/// A service a Space declares (an MCP server, a web app, ...), reachable
/// through a protocol-transparent pipe: loopback locally, or a URL.
#[derive(Clone)]
pub struct SpaceService {
    /// How requests reach it.
    pub source: ServiceSource,
    /// Its MCP endpoint path (default `/mcp`).
    pub mcp_path: String,
}

impl std::fmt::Debug for SpaceService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpaceService")
            .field("mcp_path", &self.mcp_path)
            .finish_non_exhaustive()
    }
}

impl SpaceService {
    /// Where the service is reachable from this process (URL and headers).
    pub async fn endpoint(&self) -> Result<ServiceEndpoint> {
        match &self.source {
            ServiceSource::Sandbox(s) => Ok(s.endpoint().await?),
            ServiceSource::Url(e) => Ok(e.clone()),
            ServiceSource::Issued(ask) => ask().await,
        }
    }

    /// Its MCP endpoint (URL and headers), for any MCP client.
    pub async fn mcp_config(&self) -> Result<McpConfig> {
        Ok(McpConfig::of(&self.endpoint().await?, Some(&self.mcp_path)))
    }
}

/// Media / tunnel WebSockets through a gateway need the gateway's own
/// credentials next to the ticket.
#[derive(Clone)]
pub(crate) enum Gateway {
    /// Fixed headers (a `cua daemon` env passthrough: its loopback bearer).
    Headers(Vec<(String, String)>),
}

pub(crate) struct SpaceInner {
    pub(crate) id: SpaceId,
    pub(crate) name: String,
    /// `None`: the image runs no cua-spacesd (capabilities are empty).
    pub(crate) env: Option<SpacesdClient>,
    pub(crate) caps: pb::GetCapabilitiesResponse,
    pub(crate) token: Option<String>,
    pub(crate) gateway: Option<Gateway>,
    /// Declared services (never `env`).
    pub(crate) services: BTreeMap<String, SpaceService>,
    /// One MCP session per service, opened on first use.
    pub(crate) mcp: tokio::sync::Mutex<BTreeMap<String, Arc<McpClient>>>,
    /// The image the sandbox runs and its digest ([`Space::image`]).
    pub(crate) image: std::sync::OnceLock<(String, String)>,
    /// `(kind, arch)` from the local sandbox's record, when it has one.
    pub(crate) platform: std::sync::OnceLock<(String, String)>,
    /// Which way the spacesd connection goes ([`Space::route`]).
    pub(crate) route: std::sync::OnceLock<crate::ChannelRoute>,
    /// Why the connection took the relay's HTTPS path although the mesh
    /// was wanted ([`Space::fallback_reason`]).
    pub(crate) fallback: std::sync::OnceLock<String>,
    /// Host file of the bulk lane its spacesd connection uses, once proven.
    pub(crate) bulk: std::sync::OnceLock<std::path::PathBuf>,
    /// What the connection needs kept alive (a routed Space's forward
    /// through its host).
    pub(crate) keepalive: std::sync::OnceLock<Arc<dyn std::any::Any + Send + Sync>>,
    /// The image configuration of a Space made from a build.
    pub(crate) image_config: std::sync::OnceLock<crate::build::ImageConfig>,
    /// Why no cua-spacesd answered when this connected (`endpoint`,
    /// `reason`), for a Space connected without one.
    pub(crate) spacesd_unavailable: std::sync::OnceLock<(String, String)>,
    /// Set when this connection's host cannot carry the presence datagram
    /// channel ([`Space::without_presence_datagrams`]).
    pub(crate) no_presence_datagrams: std::sync::OnceLock<()>,
    /// When that was noted ([`Space::spacesd_retry_due`]).
    pub(crate) spacesd_unavailable_at: std::sync::OnceLock<std::time::Instant>,
}

/// A connected Space. Cheap to clone; every clone shares one spacesd
/// connection.
///
/// A Space is any sandbox: lifecycle, declared services and generic MCP
/// ([`Space::call_tool`] with `service=<declared service>`) work on any
/// image. The spacesd primitives check the feature they need with
/// [`Space::require`] first, so an unsupported call (or any spacesd call
/// on an image without cua-spacesd, whose capability set is empty) fails
/// at once with [`Error::CapabilityMissing`] naming the feature, instead of
/// failing late with a transport error.
#[derive(Clone)]
pub struct Space {
    pub(crate) inner: Arc<SpaceInner>,
}

impl std::fmt::Debug for Space {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Space")
            .field("id", &self.inner.id.to_string())
            .field("name", &self.inner.name)
            .field("spacesd", &self.inner.caps.version)
            .field("services", &self.inner.services.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Space {
    pub(crate) fn new(
        id: SpaceId,
        name: String,
        env: Option<SpacesdClient>,
        caps: pb::GetCapabilitiesResponse,
        token: Option<String>,
        gateway: Option<Gateway>,
        services: BTreeMap<String, SpaceService>,
    ) -> Self {
        Self {
            inner: Arc::new(SpaceInner {
                id,
                name,
                env,
                caps,
                token,
                gateway,
                services,
                mcp: Default::default(),
                image: Default::default(),
                platform: Default::default(),
                route: Default::default(),
                fallback: Default::default(),
                bulk: Default::default(),
                keepalive: Default::default(),
                image_config: Default::default(),
                spacesd_unavailable: Default::default(),
                spacesd_unavailable_at: Default::default(),
                no_presence_datagrams: Default::default(),
            }),
        }
    }

    /// A Space over declared services only, without cua-spacesd (for
    /// example a `cua daemon` passthrough of a registered generic Space):
    /// capabilities are empty and every spacesd primitive fails with
    /// [`Error::CapabilityMissing`].
    pub fn generic(
        id: SpaceId,
        name: impl Into<String>,
        services: BTreeMap<String, SpaceService>,
    ) -> Self {
        Self::new(
            id,
            name.into(),
            None,
            Default::default(),
            None,
            None,
            services,
        )
    }

    /// A Space over a spacesd connection someone else established: the
    /// `cua daemon` env passthrough for a registered Space (`cua-sdk` in
    /// daemon mode builds one from `SpaceService.ConnectSpace`), or any
    /// already-connected [`SpacesdClient`] (for example a sandbox the `cua` CLI
    /// resolved). `ws_headers` are sent on media / tunnel WebSockets next to
    /// the ticket. Performs no I/O; `caps` is the handshake the caller did.
    pub fn attach(
        id: SpaceId,
        name: impl Into<String>,
        env: SpacesdClient,
        caps: pb::GetCapabilitiesResponse,
        ws_headers: Vec<(String, String)>,
    ) -> Self {
        let gateway = (!ws_headers.is_empty()).then_some(Gateway::Headers(ws_headers));
        Self::new(
            id,
            name.into(),
            Some(env),
            caps,
            None,
            gateway,
            BTreeMap::new(),
        )
    }

    /// Adds declared services to a handle built with [`Space::attach`].
    pub fn with_services(self, services: BTreeMap<String, SpaceService>) -> Self {
        match Arc::try_unwrap(self.inner) {
            Ok(mut inner) => {
                inner.services.extend(services);
                Self {
                    inner: Arc::new(inner),
                }
            }
            Err(shared) => {
                let mut all = shared.services.clone();
                all.extend(services);
                let space = Self::new(
                    shared.id.clone(),
                    shared.name.clone(),
                    shared.env.clone(),
                    shared.caps.clone(),
                    shared.token.clone(),
                    shared.gateway.clone(),
                    all,
                );
                if let Some(route) = shared.route.get() {
                    space.set_route(route.clone());
                }
                if let Some(reason) = shared.fallback.get() {
                    space.set_fallback_reason(reason.clone());
                }
                if shared.no_presence_datagrams.get().is_some() {
                    let _ = space.inner.no_presence_datagrams.set(());
                }
                space
            }
        }
    }

    /// The environment, working directory and user of the build this Space
    /// was made from; commands run through [`Space::shell_command`] get
    /// them.
    pub fn image_config(&self) -> Option<&crate::build::ImageConfig> {
        self.inner.image_config.get()
    }

    /// Records the image configuration of a Space made from a build (the
    /// `cua daemon` reports it in the Space's record).
    pub fn with_image_config(self, config: crate::build::ImageConfig) -> Self {
        self.set_image_config(config);
        self
    }

    pub(crate) fn set_image_config(&self, config: crate::build::ImageConfig) {
        let _ = self.inner.image_config.set(config);
    }

    /// Which way this Space's spacesd calls go (see [`crate::ChannelRoute`]),
    /// when known: set by [`crate::Spaces`] on connect, or by whoever
    /// attached the connection ([`Space::with_route`]).
    pub fn route(&self) -> Option<&crate::ChannelRoute> {
        self.inner.route.get()
    }

    /// Records the route of a connection someone else established (for
    /// example the route a `cua daemon` reported for its passthrough).
    pub fn with_route(self, route: crate::ChannelRoute) -> Self {
        self.set_route(route);
        self
    }

    /// Keeps presence cursors on the `Join` stream and `UpdateCursor`: this
    /// handle never asks for the QUIC datagram channel. For a connection
    /// someone else established whose host is not the Space's own (a
    /// `cua daemon` passthrough on loopback), where the channel would be
    /// dialled at the passthrough's host with the Space's UDP port and could
    /// never answer.
    pub fn without_presence_datagrams(self) -> Self {
        let _ = self.inner.no_presence_datagrams.set(());
        self
    }

    /// Whether presence may ask for the QUIC datagram channel: not through
    /// a gateway or the relay (they carry streams, not UDP), nor on a handle
    /// built [`Space::without_presence_datagrams`].
    pub(crate) fn presence_datagrams_reachable(&self) -> bool {
        self.inner.no_presence_datagrams.get().is_none()
            && !matches!(
                self.provider(),
                crate::Provider::Cloud | crate::Provider::Relay
            )
    }

    /// What carries this Space's connection (see [`crate::Transport`]):
    /// `relay_https` means the relay can read the session in transit.
    pub fn transport(&self) -> crate::Transport {
        self.route()
            .map(crate::ChannelRoute::transport)
            .unwrap_or(crate::Transport::Unknown)
    }

    /// Why this Space took the relay's HTTPS path although the mesh was
    /// wanted (the relay or the computer has no mesh, or the mesh did not
    /// answer); `None` on the mesh, and when the HTTPS path was chosen
    /// (`CUA_MESH=off`).
    pub fn fallback_reason(&self) -> Option<&str> {
        self.inner.fallback.get().map(String::as_str)
    }

    /// Records why another process's connection fell back to the relay's
    /// HTTPS path (the `cua daemon` reports it next to the route).
    pub fn with_fallback_reason(self, reason: impl Into<String>) -> Self {
        self.set_fallback_reason(reason.into());
        self
    }

    pub(crate) fn set_fallback_reason(&self, reason: String) {
        let _ = self.inner.fallback.set(reason);
    }

    /// The host file of the bulk lane this Space's large file transfers use
    /// (a Linux VM on this machine), when there is one.
    pub fn bulk_path(&self) -> Option<&std::path::Path> {
        self.inner.bulk.get().map(std::path::PathBuf::as_path)
    }

    pub(crate) fn set_bulk_path(&self, path: std::path::PathBuf) {
        let _ = self.inner.bulk.set(path);
    }

    pub(crate) fn set_route(&self, route: crate::ChannelRoute) {
        let _ = self.inner.route.set(route);
    }

    /// The image the sandbox runs (as requested) and the digest of the
    /// variant that runs, when known: local Spaces from their sandbox
    /// record; `None` for a Space added by address.
    pub fn image(&self) -> Option<(&str, &str)> {
        self.inner
            .image
            .get()
            .map(|(r, d)| (r.as_str(), d.as_str()))
    }

    pub(crate) fn set_image(&self, reference: String, digest: String) {
        let _ = self.inner.image.set((reference, digest));
    }

    /// Container, VM or microVM (`container`, `vm`, `microvm`) and CPU
    /// architecture (`arm64`, `amd64`): the kind the local runtime recorded
    /// (a microVM's guest reports itself as a container), else what the guest
    /// reported at the handshake. Empty when unknown.
    pub fn platform(&self) -> (String, String) {
        use pb::{Architecture, Runtime};
        let caps = self.capabilities();
        let recorded = self.inner.platform.get().cloned().unwrap_or_default();
        let kind = match caps.runtime() {
            Runtime::Container | Runtime::Gvisor => "container",
            Runtime::Qemu | Runtime::Kubevirt | Runtime::Lume | Runtime::Hyperv => "vm",
            _ => "",
        };
        let arch = match caps.arch() {
            Architecture::Arm64 => "arm64",
            Architecture::X8664 => "amd64",
            _ => "",
        };
        let or = |live: &str, rec: String| {
            if live.is_empty() {
                rec
            } else {
                live.to_string()
            }
        };
        // What the runtime that runs it recorded wins over what the guest
        // says of itself (a microVM's guest reports a container).
        (or(&recorded.0, kind.to_string()), or(arch, recorded.1))
    }

    pub(crate) fn set_platform(&self, kind: String, arch: String) {
        let _ = self.inner.platform.set((kind, arch));
    }

    /// The canonical id.
    pub fn id(&self) -> &SpaceId {
        &self.inner.id
    }

    /// Display name.
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// The provider.
    pub fn provider(&self) -> Provider {
        self.inner.id.provider()
    }

    /// The spacesd client, for anything the Spaces API does not wrap.
    /// Fails with [`Error::CapabilityMissing`] (`spacesd`) when the image
    /// runs no cua-spacesd, or [`Error::SpacesdNotAvailable`] when a
    /// recorded connection attempt failed or had no route to the Space.
    pub fn spacesd(&self) -> Result<&SpacesdClient> {
        self.inner.env.as_ref().ok_or_else(|| self.no_spacesd())
    }

    /// Whether the image runs cua-spacesd.
    pub fn has_spacesd(&self) -> bool {
        self.inner.env.is_some()
    }

    pub(crate) fn set_spacesd_unavailable(&self, endpoint: String, reason: String) {
        let _ = self.inner.spacesd_unavailable.set((endpoint, reason));
        let _ = self
            .inner
            .spacesd_unavailable_at
            .set(std::time::Instant::now());
    }

    /// Whether this connection was made without the cua-spacesd its image
    /// publishes (it didn't answer then: the Space or its runtime was still
    /// waking, as after a daemon restart) at least `after` ago, so a new
    /// connection may find it. A Space whose image runs no cua-spacesd is
    /// never due.
    pub(crate) fn spacesd_retry_due(&self, after: std::time::Duration) -> bool {
        self.inner.env.is_none()
            && self
                .inner
                .spacesd_unavailable_at
                .get()
                .is_some_and(|at| at.elapsed() >= after)
    }

    /// Endpoint and static route-error label when no cua-spacesd answered
    /// because this host has no route to a local VM. Pure and non-blocking:
    /// unlike [`Self::spacesd_unreachable_cause`], it does not call
    /// `cua_vmm::probe::unreachable_error` (which may spawn `ioreg` on macOS).
    pub(crate) fn spacesd_unreachable_route(&self) -> Option<(String, &'static str)> {
        if !matches!(self.inner.id, SpaceId::Local { .. }) {
            return None;
        }
        let (endpoint, reason) = self.inner.spacesd_unavailable.get()?;
        let label = unreachable_reason_label(reason)?;
        Some((endpoint.clone(), label))
    }

    /// When no cua-spacesd answered because this host has no route to a
    /// local VM (on macOS: Local Network privacy blocks this process), the
    /// cause in words, naming the app to allow. `None` for any other reason
    /// (still starting, nothing listening) or a Space that is not local.
    ///
    /// Calls `cua_vmm::probe::unreachable_error`, which may inspect host state
    /// (spawning `ioreg` on macOS); async retry paths should classify via
    /// `spacesd_unreachable_route` and format on a blocking thread only when
    /// returning an error.
    pub fn spacesd_unreachable_cause(&self) -> Option<String> {
        let (endpoint, label) = self.spacesd_unreachable_route()?;
        Some(format_unreachable_cause(&endpoint, label))
    }

    /// Formatted reason recorded when connecting could not reach cua-spacesd
    /// (for example `connection refused` while waking, or an unpublished port
    /// on a Space known to run it). `None` when the Space has no recorded
    /// connect failure.
    pub(crate) fn spacesd_unavailable_reason(&self) -> Option<String> {
        let (endpoint, reason) = self.inner.spacesd_unavailable.get()?;
        Some(unavailable_reason(endpoint, reason))
    }

    fn no_spacesd(&self) -> Error {
        if let Some(cause) = self.spacesd_unreachable_cause() {
            return Error::SpacesdNotAvailable {
                space: self.inner.id.to_string(),
                reason: format!("cua-spacesd is not reachable: {cause}"),
            };
        }
        if let Some(reason) = self.spacesd_unavailable_reason() {
            return Error::SpacesdNotAvailable {
                space: self.inner.id.to_string(),
                reason,
            };
        }
        Error::CapabilityMissing {
            space: self.inner.id.to_string(),
            feature: SPACESD_FEATURE.into(),
            limitation: "this Space's image runs no cua-spacesd; only its declared \
                         services and generic MCP (list_tools/call_tool with service=...) \
                         are available"
                .into(),
        }
    }

    /// `GetCapabilities` as of connecting (empty without cua-spacesd).
    pub fn capabilities(&self) -> &pb::GetCapabilitiesResponse {
        &self.inner.caps
    }

    /// The declared services (never `env`), by name.
    pub fn declared_services(&self) -> &BTreeMap<String, SpaceService> {
        &self.inner.services
    }

    /// The spacesd token this connection uses (needed by in-guest agents'
    /// MCP config for the driver's `/mcp`).
    pub fn env_token(&self) -> Option<&str> {
        self.inner.token.as_deref()
    }

    /// A feature entry by canonical name.
    pub fn feature(&self, name: &str) -> Option<&pb::Feature> {
        self.inner.caps.features.iter().find(|f| f.name == name)
    }

    /// Whether the driver reports `name` as supported.
    pub fn supports(&self, name: &str) -> bool {
        self.feature(name).is_some_and(|f| f.supported)
    }

    /// Fails with [`Error::CapabilityMissing`] unless `name` is supported,
    /// or [`Error::SpacesdNotAvailable`] when a recorded connection attempt
    /// could not reach cua-spacesd.
    pub fn require(&self, name: &str) -> Result<()> {
        if self.inner.env.is_none() {
            let mut e = self.no_spacesd();
            if let Error::CapabilityMissing { feature, .. } = &mut e {
                *feature = name.into();
            }
            return Err(e);
        }
        match self.feature(name) {
            Some(f) if f.supported => Ok(()),
            Some(f) => Err(Error::CapabilityMissing {
                space: self.inner.id.to_string(),
                feature: name.into(),
                limitation: f.limitation.clone(),
            }),
            None => Err(Error::CapabilityMissing {
                space: self.inner.id.to_string(),
                feature: name.into(),
                limitation: unreported_feature_limitation(&self.inner.caps.version, name),
            }),
        }
    }

    /// Fails unless at least one of `names` is supported; the error names the
    /// first.
    pub fn require_any(&self, names: &[&str]) -> Result<()> {
        if names.iter().any(|n| self.supports(n)) {
            return Ok(());
        }
        self.require(names.first().copied().unwrap_or_default())
    }

    /// The guest OS family.
    pub fn os_family(&self) -> pb::OsFamily {
        self.inner
            .caps
            .os
            .as_ref()
            .and_then(|o| pb::OsFamily::try_from(o.family).ok())
            .unwrap_or(pb::OsFamily::Unspecified)
    }

    /// The connected handshake's canonical (family, name, pretty name).
    /// `None` means no spacesd: preserve the registry/discovery metadata.
    /// A missing or unrecognized live family returns three empty strings,
    /// so consumers clear stale OS metadata together. Never uses the image
    /// catalog or refreshes the connection.
    pub fn reported_os(&self) -> Option<(&'static str, &str, &str)> {
        if !self.has_spacesd() {
            return None;
        }
        let family = crate::spaces::os_family(self.capabilities());
        match (family, self.capabilities().os.as_ref()) {
            ("", _) | (_, None) => Some(("", "", "")),
            (family, Some(os)) => Some((family, &os.name, &os.pretty_name)),
        }
    }

    /// Whether the guest is Windows (shell commands go through `cmd /C`).
    pub fn is_windows(&self) -> bool {
        self.os_family() == pb::OsFamily::Windows
    }

    /// Headers a WebSocket to this Space's spacesd needs besides its
    /// ticket (a `cua daemon` passthrough's loopback bearer).
    pub async fn websocket_headers(&self) -> Result<Vec<(String, String)>> {
        match &self.inner.gateway {
            None => Ok(vec![]),
            Some(Gateway::Headers(h)) => Ok(h.clone()),
        }
    }

    /// Absolute `ws(s)://` URL for a driver-relative path such as the
    /// `ws_path` of a media, tunnel or hotspot ticket.
    pub fn websocket_url(&self, ws_path: &str) -> Result<String> {
        Ok(self.spacesd()?.endpoint().ws_url(ws_path))
    }

    /// Opens the WebSocket a guest's ticket names (`ws_path`), with this
    /// Space's gateway headers. It is routed like the Space's RPCs and its
    /// whole setup is bounded by their connect timeout: a guest that takes
    /// the connection and never answers the upgrade is an error, not a wait
    /// without end. `what` names the socket in that error.
    #[cfg(any(
        feature = "spaces-hotspot",
        feature = "spaces-volume",
        feature = "spaces-spawn"
    ))]
    pub(crate) async fn open_websocket(
        &self,
        what: &str,
        ws_path: &str,
        config: Option<WebSocketConfig>,
    ) -> Result<cua_spacesd_client::RoutedWebSocket> {
        let mut request = self
            .websocket_url(ws_path)?
            .into_client_request()
            .map_err(|e| Error::Stream(format!("{what} socket: {e}")))?;
        for (k, v) in self.websocket_headers().await? {
            if let (Ok(k), Ok(v)) = (
                http::HeaderName::from_bytes(k.as_bytes()),
                http::HeaderValue::from_str(&v),
            ) {
                request.headers_mut().insert(k, v);
            }
        }
        let timeout = self.spacesd()?.connect_timeout();
        let (ws, _) = cua_spacesd_client::connect_websocket(request, config, timeout)
            .await
            .map_err(|e| Error::Stream(format!("{what} socket: {e}")))?;
        Ok(ws)
    }
}

/// A registered Space as listed, whether or not it is connected.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SpaceInfo {
    /// Canonical id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// The name it was given with [`crate::Spaces::rename`], which apps
    /// show in place of [`Self::name`]; empty when it keeps the one it was
    /// created with. A relay machine is renamed on the relay, so its
    /// `name` changes instead.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    /// `local`, `direct` or `relay`.
    pub provider: Provider,
    /// spacesd version at the last handshake.
    pub spacesd_version: String,
    /// Supported features at the last handshake.
    pub features: Vec<String>,
    /// Guest OS family at the last handshake: `linux`, `macos`, `windows`,
    /// or empty when not reported.
    pub os: String,
    /// Guest OS product or distribution at the last handshake ("Ubuntu",
    /// "macOS"), or empty when not reported.
    #[serde(default)]
    pub os_name: String,
    /// The guest's full OS string at the last handshake ("Ubuntu 24.04.3
    /// LTS"), or empty when the driver does not report one.
    #[serde(default)]
    pub os_pretty_name: String,
    /// The image the sandbox runs, or empty when unknown (added by address).
    #[serde(default)]
    pub image: String,
    /// The digest of the variant that runs, or empty.
    #[serde(default)]
    pub image_digest: String,
    /// `container` or `vm`, or empty when unknown.
    #[serde(default)]
    pub kind: String,
    /// The guest's CPU architecture (`arm64`, `amd64`), or empty.
    #[serde(default)]
    pub arch: String,
    /// Declared services (never `env`), for example `mcp`.
    #[serde(default)]
    pub services: Vec<String>,
    /// When it was added (RFC 3339), if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_at: Option<String>,
    /// For a Space one of your machines provides (`on="host:<machine>"`):
    /// that host's relay machine id, or for a host added by its direct
    /// address, that host's Space id (`direct:<addr>:<port>`). Empty
    /// otherwise. Lists group these Spaces under their host.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    /// The host's display name, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_name: String,
    /// How it turns off and on again ([`crate::Spaces::stop`],
    /// [`crate::Spaces::start`]): `suspend` (its memory is kept), `stop`
    /// (its disk is kept), or empty when it cannot.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub power: String,
    /// `running`, `suspended` or `stopped` as cua last recorded it; empty
    /// when unknown (a Space one of your machines provides is reachable
    /// while it runs).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub power_state: String,
    /// A Space in your own cloud: the provider (`aws`, `gcp`, `hetzner`, `modal`);
    /// empty otherwise.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cloud: String,
    /// Where it runs ("AWS · us-west-2").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cloud_place: String,
    /// How this device would delete it permanently: `here` (this home
    /// created and records it), `host:<machine>` (ask the device that
    /// created it, through the relay) or `elsewhere` (only there). Empty
    /// for other Spaces.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cloud_delete: String,
    /// A relay machine the relay says cannot be reached now: `offline`
    /// (its driver is not connected) or `not sharing` (its owner stopped
    /// sharing it). Empty when reachable, and for other Spaces.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// A durable Space ([`crate::durable`]): its name. It is created again
    /// on another of your machines when its machine goes away. Empty for
    /// other Spaces.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub durable: String,
    /// Why a local Space stopped without being asked to, in plain words
    /// ("out of memory", "killed", "exited with code 1"); empty otherwise,
    /// and once it is started again.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stop_reason: String,
    /// Named volumes mounted in the Space ([`crate::named_volumes`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<crate::named_volumes::VolumeMount>,
    /// Labels set when it was created (`SpaceCreate::labels`): up to 64
    /// pairs, keys up to 63 bytes, values up to 256. Kept by the device
    /// that created the Space.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, String>,
    /// The Space no list shows: the home that warms in the background for
    /// Home's prompt box until a person writes into it. `ls` and the tools
    /// still return it, marked here, so it can be found, used, stopped or
    /// deleted; it is not on the owner's account until then
    /// ([`crate::registry::HIDDEN_LABEL`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// When the Space ends (Unix seconds), as set by
    /// [`crate::Spaces::set_lifetime`]; 0 when it has no lifetime.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub expires_at_unix: u64,
    /// What happens then: `delete` or `suspend`; empty without a lifetime.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub on_expire: String,
    /// When the Space was created (Unix seconds): the moment a create
    /// finished, or for a Space added by address the time it was added. 0
    /// when unknown (a machine only the relay lists).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub created_at_unix: u64,
    /// The egress policy last set on the Space ([`crate::egress`]); empty
    /// when it has none.
    #[serde(default, skip_serializing_if = "crate::egress::EgressPolicy::is_empty")]
    pub egress: crate::egress::EgressPolicy,
    /// Where that policy is enforced: [`crate::egress::Enforcement::Host`]
    /// (outside the guest, by the host the Space runs on); `None` without
    /// one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_enforced: Option<crate::egress::Enforcement>,
    /// Its network settings ([`crate::network`]), with a note when its
    /// network is not what was asked. `None` when this computer keeps no
    /// record of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::network::SpaceNetwork>,
    /// Its place in a tree of Spaces ([`crate::tree`]): `None` for a
    /// top-level Space with nothing recorded about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<crate::tree::TreeLink>,
    /// When viewers may move the clipboard between this computer and the
    /// Space ([`crate::clipboard`]). `viewing` unless it was set.
    #[serde(
        default,
        skip_serializing_if = "crate::clipboard::ClipboardSetting::is_default"
    )]
    pub clipboard: crate::clipboard::ClipboardSetting,
    /// What it sees of the Cua Volume: its own folder (the default) or
    /// nothing.
    #[serde(
        default,
        skip_serializing_if = "crate::registry::VolumeSetting::is_own"
    )]
    pub volume_setting: crate::registry::VolumeSetting,
    /// A Space that is a machine on the relay: who owns it and who else
    /// has it, as this account sees it ([`crate::sharing`]). `None` for
    /// other Spaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing: Option<crate::sharing::SpaceSharing>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl SpaceInfo {
    /// For a Space one of your computers provides: that computer's Space
    /// id (`relay:<machine>`, or `direct:<addr>` for a host added by its
    /// direct address). `None` for a computer and every other Space.
    pub fn parent_space_id(&self) -> Option<String> {
        match self.host.as_str() {
            "" => None,
            h if h.starts_with("direct:") => Some(h.to_string()),
            h => Some(format!("relay:{h}")),
        }
    }

    /// The name people see: [`Self::display_name`] when it was renamed,
    /// else [`Self::name`].
    pub fn shown_name(&self) -> &str {
        if self.display_name.is_empty() {
            &self.name
        } else {
            &self.display_name
        }
    }

    pub(crate) fn from_record(record: &cua_proto::daemon::v1::Space) -> Result<Self> {
        let id = SpaceId::parse(&record.id)?;
        Ok(Self {
            id: record.id.clone(),
            name: record.name.clone(),
            display_name: record.display_name.clone(),
            provider: id.provider(),
            spacesd_version: record.spacesd_version.clone(),
            features: record.features.clone(),
            os: record.os.clone(),
            os_name: record.os_name.clone(),
            os_pretty_name: record.os_pretty_name.clone(),
            image: record.image.clone(),
            image_digest: record.image_digest.clone(),
            kind: record.kind.clone(),
            arch: record.arch.clone(),
            services: record.services.clone(),
            added_at: record.added_at.as_ref().and_then(|t| rfc3339(t.seconds)),
            host: record.host.clone(),
            host_name: record.host_name.clone(),
            power: record.power.clone(),
            power_state: record.power_state.clone(),
            cloud: record.cloud.clone(),
            cloud_place: record.cloud_place.clone(),
            cloud_delete: record.cloud_delete.clone(),
            status: String::new(),
            durable: record.durable.clone(),
            stop_reason: record.stop_reason.clone(),
            volumes: record.volumes.iter().cloned().map(Into::into).collect(),
            expires_at_unix: 0,
            on_expire: String::new(),
            egress: Default::default(),
            egress_enforced: None,
            network: record
                .network_settings
                .as_ref()
                .and_then(|p| crate::network::from_pb(p).ok())
                .map(|settings| crate::network::SpaceNetwork {
                    settings,
                    note: (!record.network_note.is_empty()).then(|| record.network_note.clone()),
                    notice_pending: record.network_notice_pending,
                }),
            tree: (!record.parent.is_empty()).then(|| crate::tree::TreeLink {
                parent: Some(record.parent.clone()),
                root: (!record.root.is_empty()).then(|| record.root.clone()),
                depth: record.depth,
                origin: if record.origin.is_empty() {
                    crate::tree::ORIGIN_CHILD.into()
                } else {
                    record.origin.clone()
                },
            }),
            clipboard: record.clipboard.parse().unwrap_or_default(),
            volume_setting: crate::registry::VolumeSetting::parse(&record.volume)
                .unwrap_or_default(),
            created_at_unix: record
                .added_at
                .as_ref()
                .map_or(0, |t| t.seconds.max(0) as u64),
            labels: record
                .labels
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            hidden: record.labels.contains_key(crate::registry::HIDDEN_LABEL),
            sharing: record.sharing.clone().map(Into::into),
        })
    }
}

/// What [`crate::Spaces::stop`] or [`crate::Spaces::start`] did.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SpacePower {
    /// The Space.
    pub space: String,
    /// `running`, `suspended` or `stopped`: the state it is in now.
    pub state: String,
    /// How it turns off: `suspend` or `stop`.
    pub power: String,
    /// What happened, for people.
    pub message: String,
}

/// What [`crate::Spaces::resize`] did: the shape the Space has now.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SpaceResize {
    /// The Space.
    pub space: String,
    /// vCPUs.
    pub cpus: Option<u32>,
    /// Memory, MiB.
    pub memory_mb: Option<u64>,
    /// Disk, GiB (when it was grown).
    pub disk_gb: Option<u32>,
    /// What happened, for people.
    pub message: String,
}

impl SpacePower {
    /// The report for `space`, now in `state`, turned off with `control`.
    pub fn new(
        space: &str,
        control: cua_sandbox_core::PowerControl,
        state: cua_sandbox_core::PowerState,
    ) -> Self {
        use cua_sandbox_core::{PowerControl, PowerState};
        let message = match (state, control) {
            (PowerState::Running, PowerControl::Suspend) => format!("Resumed {space}."),
            (PowerState::Running, PowerControl::Stop) => format!("Started {space}."),
            (PowerState::Suspended, _) => {
                format!("Suspended {space} (its memory is kept, and still in use).")
            }
            (PowerState::Stopped, _) => {
                format!("Stopped {space} (its disk is kept; its memory is free).")
            }
        };
        Self {
            space: space.into(),
            state: state.as_str().into(),
            power: control.as_str().into(),
            message,
        }
    }
}

/// A timestamp another machine sent, as RFC 3339 (UTC, whole seconds).
/// `None` past the year 9999: RFC 3339 cannot write it, and formatting it
/// anyway panics.
pub(crate) fn rfc3339(seconds: i64) -> Option<String> {
    const YEAR_10000: u64 = 253_402_300_800;
    let seconds = seconds.max(0) as u64;
    (seconds < YEAR_10000).then(|| {
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        humantime::format_rfc3339_seconds(at).to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_spacesd() -> Space {
        Space::new(
            SpaceId::Local {
                name: "pipbox".into(),
            },
            "pipbox".into(),
            None,
            Default::default(),
            None,
            None,
            BTreeMap::new(),
        )
    }

    #[test]
    fn a_space_connected_while_its_spacesd_was_waking_is_dialed_again() {
        // Its image publishes cua-spacesd, which didn't answer then (the
        // daemon restarted while the Space was still waking).
        let s = no_spacesd();
        s.set_spacesd_unavailable("127.0.0.1:7000".into(), "connection refused".into());
        assert!(s.spacesd_retry_due(std::time::Duration::ZERO));
        assert!(!s.spacesd_retry_due(std::time::Duration::from_secs(3600)));
        // An image that runs no cua-spacesd is never dialed again for it.
        assert!(!no_spacesd().spacesd_retry_due(std::time::Duration::ZERO));
    }

    #[test]
    fn versions_compare_against_a_floor() {
        assert!(spacesd_older_than("0.1.0", "0.2.2"));
        assert!(spacesd_older_than("0.2.1", "0.2.2"));
        assert!(spacesd_older_than("0.0.0-mock", "0.2.2"));
        assert!(spacesd_older_than("", "0.2.2"));
        assert!(spacesd_older_than("garbage", "0.2.2"));
        assert!(!spacesd_older_than("0.2.2", "0.2.2"));
        assert!(!spacesd_older_than("v0.3.0", "0.2.2"));
        assert!(!spacesd_older_than("1.0.0-rc.1", "0.2.2"));
        assert!(!spacesd_older_than("0.1.0", "not-a-version"));
    }

    #[test]
    fn an_unreported_feature_names_the_release_to_update_to() {
        assert_eq!(spacesd_floor("relay_attach"), Some("0.2.2"));
        let old = unreported_feature_limitation("0.1.0", "relay_attach");
        assert!(old.contains("cua-spacesd 0.1.0 is too old"), "{old}");
        assert!(old.contains("cua-spacesd 0.2.2 or newer"), "{old}");
        // A current driver that still lacks it, or a feature without a
        // floor, keeps the plain text.
        assert_eq!(
            unreported_feature_limitation("0.3.0", "relay_attach"),
            "cua-spacesd 0.3.0 does not report this feature"
        );
        assert_eq!(
            unreported_feature_limitation("0.1.0", "pty"),
            "cua-spacesd 0.1.0 does not report this feature"
        );
    }

    #[test]
    fn rfc3339_formats_known_instants() {
        let at = |seconds| super::rfc3339(seconds);
        assert_eq!(at(1_758_300_000).as_deref(), Some("2025-09-19T16:40:00Z"));
        assert_eq!(at(0).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(at(-5).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(at(253_402_300_799).as_deref(), Some("9999-12-31T23:59:59Z"));
        assert_eq!(at(253_402_300_800), None);
        assert_eq!(at(i64::MAX), None);
    }
}

fn has_os_error(lower: &str, code: &str) -> bool {
    const PREFIX: &str = "os error ";
    let mut rest = lower;
    while let Some(idx) = rest.find(PREFIX) {
        let after_prefix = &rest[idx + PREFIX.len()..];
        if let Some(after_code) = after_prefix.strip_prefix(code)
            && !after_code
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit)
        {
            return true;
        }
        rest = after_prefix;
    }
    false
}

/// Static cause label when `reason` reports a missing route or unreachable network.
pub(crate) fn unreachable_reason_label(reason: &str) -> Option<&'static str> {
    let l = reason.to_ascii_lowercase();
    let host_errno = has_os_error(&l, "10065")
        || (cfg!(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )) && has_os_error(&l, "65"))
        || (cfg!(target_os = "linux") && has_os_error(&l, "113"));
    let net_errno = has_os_error(&l, "10051")
        || (cfg!(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )) && has_os_error(&l, "51"))
        || (cfg!(target_os = "linux") && has_os_error(&l, "101"));
    if l.contains("no route to host")
        || l.contains("unreachable host")
        || l.contains("host unreachable")
        || host_errno
    {
        Some("No route to host")
    } else if l.contains("network is unreachable")
        || l.contains("unreachable network")
        || l.contains("network unreachable")
        || net_errno
    {
        Some("Network is unreachable")
    } else {
        None
    }
}

/// Formats the unreachable cause for an endpoint and classified route label.
/// Calls `cua_vmm::probe::unreachable_error`, which may spawn `ioreg` on macOS,
/// so async callers should invoke it via `tokio::task::spawn_blocking`.
pub(crate) fn format_unreachable_cause(endpoint: &str, label: &str) -> String {
    let addr = endpoint
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/');
    cua_vmm::probe::unreachable_error(addr, &label).to_string()
}

/// [`Space::spacesd_unreachable_cause`] from the endpoint and the
/// connect's reason. Calls [`format_unreachable_cause`].
#[cfg(test)]
fn unreachable_cause(endpoint: &str, reason: &str) -> Option<String> {
    let label = unreachable_reason_label(reason)?;
    Some(format_unreachable_cause(endpoint, label))
}

pub(crate) fn unavailable_reason(endpoint: &str, reason: &str) -> String {
    let endpoint = endpoint.trim();
    let trimmed = endpoint.trim_end_matches('/');
    let detail = reason.trim();
    if detail.is_empty() {
        "cua-spacesd is not reachable yet".into()
    } else if endpoint.is_empty()
        || detail.contains(endpoint)
        || (!trimmed.is_empty() && detail.contains(trimmed))
    {
        format!("cua-spacesd is not reachable: {detail}")
    } else {
        format!("cua-spacesd at {endpoint} is not reachable: {detail}")
    }
}

#[cfg(test)]
mod unreachable_tests {
    use super::*;

    fn local_without_spacesd() -> Space {
        Space::new(
            SpaceId::Local {
                name: "test-vm".into(),
            },
            "test-vm".into(),
            None,
            Default::default(),
            None,
            None,
            BTreeMap::new(),
        )
    }

    #[test]
    fn no_route_to_a_local_vm_names_local_network_access() {
        let reason = "nothing answered at http://192.168.64.191:3211/ (it may still be starting; \
                      retry in a few seconds): grpc: transport error (No route to host (os error 65))";
        let c = unreachable_cause("http://192.168.64.191:3211/", reason).unwrap();
        assert!(c.contains("192.168.64.191:3211"), "{c}");
        if cfg!(target_os = "macos") {
            assert!(c.contains("Local Network access is not available"), "{c}");
        }
        assert!(unreachable_cause("http://x:1", "nothing answered: connection refused").is_none());
    }

    #[test]
    fn missing_spacesd_without_recorded_failure_reports_capability_missing() {
        let s = local_without_spacesd();
        let err = s.spacesd().unwrap_err();
        assert_eq!(err.tag(), "capability_missing", "{err}");
        assert!(
            matches!(&err, Error::CapabilityMissing { feature, .. } if feature == SPACESD_FEATURE),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("this Space's image runs no cua-spacesd"),
            "{msg}"
        );

        let req = s.require("pty").unwrap_err();
        assert_eq!(req.tag(), "capability_missing", "{req}");
        assert!(
            matches!(&req, Error::CapabilityMissing { feature, .. } if feature == "pty"),
            "{req:?}"
        );
        assert!(
            req.to_string()
                .contains("this Space's image runs no cua-spacesd"),
            "{req}"
        );
    }

    #[test]
    fn no_route_to_host_reports_unreachable_cause_instead_of_missing_image_driver() {
        let s = local_without_spacesd();
        s.set_spacesd_unavailable(
            "http://192.0.2.10:3211/".into(),
            "nothing answered at http://192.0.2.10:3211/: grpc: transport error \
             (No route to host (os error 65))"
                .into(),
        );
        for err in [s.spacesd().unwrap_err(), s.require("pty").unwrap_err()] {
            assert_eq!(err.tag(), "spacesd_not_available", "{err}");
            assert!(matches!(err, Error::SpacesdNotAvailable { .. }), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("192.0.2.10:3211"), "{msg}");
            assert!(msg.contains("No route to host"), "{msg}");
            if cfg!(target_os = "macos") {
                assert!(
                    msg.contains("Local Network access is not available"),
                    "{msg}"
                );
            } else {
                assert!(
                    msg.contains("network route to the guest is not available"),
                    "{msg}"
                );
            }
            assert!(!msg.contains("runs no cua-spacesd"), "{msg}");
            assert!(!msg.contains("has no cua-spacesd"), "{msg}");
            assert!(!msg.contains("does not support"), "{msg}");
        }
    }

    #[test]
    fn network_is_unreachable_reports_unreachable_cause_instead_of_missing_image_driver() {
        let s = local_without_spacesd();
        s.set_spacesd_unavailable(
            "http://192.0.2.11:3211/".into(),
            "grpc: transport error (Network is unreachable)".into(),
        );
        for err in [s.spacesd().unwrap_err(), s.require("pty").unwrap_err()] {
            assert_eq!(err.tag(), "spacesd_not_available", "{err}");
            assert!(matches!(err, Error::SpacesdNotAvailable { .. }), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("192.0.2.11:3211"), "{msg}");
            assert!(msg.contains("Network is unreachable"), "{msg}");
            if cfg!(target_os = "macos") {
                assert!(
                    msg.contains("Local Network access is not available"),
                    "{msg}"
                );
            } else {
                assert!(
                    msg.contains("network route to the guest is not available"),
                    "{msg}"
                );
            }
            assert!(!msg.contains("runs no cua-spacesd"), "{msg}");
            assert!(!msg.contains("has no cua-spacesd"), "{msg}");
            assert!(!msg.contains("does not support"), "{msg}");
        }
    }

    #[test]
    fn connection_refused_reports_recorded_reason_instead_of_missing_image_driver() {
        let s = local_without_spacesd();
        s.set_spacesd_unavailable("http://127.0.0.1:3211/".into(), "connection refused".into());
        for err in [s.spacesd().unwrap_err(), s.require("pty").unwrap_err()] {
            assert_eq!(err.tag(), "spacesd_not_available", "{err}");
            assert!(matches!(err, Error::SpacesdNotAvailable { .. }), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("127.0.0.1:3211"), "{msg}");
            assert!(msg.contains("connection refused"), "{msg}");
            assert!(!msg.contains("runs no cua-spacesd"), "{msg}");
            assert!(!msg.contains("has no cua-spacesd"), "{msg}");
            assert!(!msg.contains("does not support"), "{msg}");
        }

        // Empty, whitespace-only, and already-embedded (including without
        // trailing slash) endpoints avoid broken or duplicated URLs.
        assert_eq!(
            unavailable_reason("", "the Space's cua-spacesd port is not published yet"),
            "cua-spacesd is not reachable: the Space's cua-spacesd port is not published yet"
        );
        assert_eq!(
            unavailable_reason("   \t ", "connection refused"),
            "cua-spacesd is not reachable: connection refused"
        );
        assert_eq!(
            unavailable_reason("  http://127.0.0.1:3211/  ", "connection refused"),
            "cua-spacesd at http://127.0.0.1:3211/ is not reachable: connection refused"
        );
        assert_eq!(
            unavailable_reason(
                "http://127.0.0.1:3211/",
                "nothing answered at http://127.0.0.1:3211/: connection refused"
            ),
            "cua-spacesd is not reachable: nothing answered at http://127.0.0.1:3211/: connection refused"
        );
        assert_eq!(
            unavailable_reason(
                "http://127.0.0.1:3211/",
                "nothing answered at http://127.0.0.1:3211: connection refused"
            ),
            "cua-spacesd is not reachable: nothing answered at http://127.0.0.1:3211: connection refused"
        );
        // A slash-only endpoint must not match an arbitrary detail via an empty trimmed string.
        assert_eq!(
            unavailable_reason("/", "connection refused"),
            "cua-spacesd at / is not reachable: connection refused"
        );
    }

    #[test]
    fn spacesd_unreachable_route_only_matches_local_route_errors() {
        let local = local_without_spacesd();
        assert_eq!(local.spacesd_unreachable_route(), None);

        let local_route = local_without_spacesd();
        local_route.set_spacesd_unavailable(
            "http://192.0.2.12:3211/".into(),
            "grpc: transport error (os error 10065)".into(),
        );
        assert_eq!(
            local_route.spacesd_unreachable_route(),
            Some(("http://192.0.2.12:3211/".into(), "No route to host"))
        );

        let local_refused = local_without_spacesd();
        local_refused
            .set_spacesd_unavailable("http://127.0.0.1:3211/".into(), "connection refused".into());
        assert_eq!(local_refused.spacesd_unreachable_route(), None);

        let direct = Space::new(
            SpaceId::Direct {
                authority: "192.0.2.12:3211".into(),
            },
            "direct".into(),
            None,
            Default::default(),
            None,
            None,
            BTreeMap::new(),
        );
        direct.set_spacesd_unavailable("http://192.0.2.12:3211/".into(), "No route to host".into());
        assert_eq!(direct.spacesd_unreachable_route(), None);
    }

    #[test]
    fn unreachable_reason_label_handles_cross_platform_variants_and_errno_boundaries() {
        for host in [
            "No route to host",
            "grpc: transport error (no route to host)",
            "A socket operation was attempted to an unreachable host.",
            "Host unreachable",
            "grpc: transport error (os error 10065)",
            "os error 10065",
            "os error 100650 then os error 10065",
        ] {
            assert_eq!(
                unreachable_reason_label(host),
                Some("No route to host"),
                "{host}"
            );
        }

        for net in [
            "Network is unreachable",
            "A socket operation was attempted to an unreachable network.",
            "network unreachable",
            "grpc: transport error (os error 10051)",
            "os error 10051",
            "os error 100510 then os error 10051",
        ] {
            assert_eq!(
                unreachable_reason_label(net),
                Some("Network is unreachable"),
                "{net}"
            );
        }

        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            assert_eq!(
                unreachable_reason_label("grpc: (os error 65)"),
                Some("No route to host")
            );
            assert_eq!(
                unreachable_reason_label("grpc: (os error 51)"),
                Some("Network is unreachable")
            );
            assert_eq!(unreachable_reason_label("grpc: (os error 113)"), None);
            assert_eq!(unreachable_reason_label("grpc: (os error 101)"), None);
        }

        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                unreachable_reason_label("grpc: (os error 113)"),
                Some("No route to host")
            );
            assert_eq!(
                unreachable_reason_label("grpc: (os error 101)"),
                Some("Network is unreachable")
            );
            assert_eq!(unreachable_reason_label("grpc: (os error 65)"), None);
            assert_eq!(unreachable_reason_label("grpc: (os error 51)"), None);
        }

        for other in [
            "grpc: (os error 650)",
            "os error 510",
            "os error 1130",
            "os error 1010",
            "os error 100650",
            "os error 100510",
            "connection refused",
        ] {
            assert_eq!(unreachable_reason_label(other), None, "{other}");
        }
    }
}
