// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The backend is a policy choice. Compositor identity is established once
//! from the peers serving this display, never from the order of environment
//! variables or from which adapter happened to return data first.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(target_os = "linux")]
pub(crate) use crate::proc_fs::peer_pid;
#[cfg(target_os = "linux")]
use anyhow::{bail, Context, Result};
#[cfg(target_os = "linux")]
use std::{os::fd::AsRawFd, time::Duration};

/// Resolve the program used for a route without launching it or
/// starting a desktop portal. The sender executes this same path.
#[cfg(target_os = "linux")]
pub(crate) fn executable(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

pub const ENABLE_WAYLAND_ENV: &str = "CUA_DRIVER_RS_ENABLE_WAYLAND";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    X11,
    XWayland,
    Wayland,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compositor {
    Mutter,
    KWin,
    Hyprland,
    Sway,
    Niri,
    Umbriel,
    Injected,
    Generic,
}

impl Compositor {
    pub fn name(self) -> &'static str {
        match self {
            Self::Mutter => "GNOME Mutter",
            Self::KWin => "KWin",
            Self::Hyprland => "Hyprland",
            Self::Sway => "Sway",
            Self::Niri => "niri",
            Self::Umbriel => "Umbriel",
            Self::Injected => "cua-compositor",
            Self::Generic => "Wayland",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessInstance {
    pub pid: u32,
    pub start_time: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attestation {
    Proven {
        peer: ProcessInstance,
        by: Proof,
    },
    Unclaimed,
    Unproven {
        claimed: Option<Compositor>,
        reason: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proof {
    Ipc,
    BusOwner,
    KWinWrapper,
}

/// Values are read together and stay private. Session diagnostics must never
/// print the contents of this map (in particular, sockets or bus addresses).
#[derive(Clone, Default)]
pub(crate) struct Endpoints(std::collections::BTreeMap<&'static str, OsString>);

impl Endpoints {
    fn read(var: impl Fn(&str) -> Option<OsString>) -> Self {
        Self(
            cua_driver_core::session_env::LINUX_SESSION_ENV
                .iter()
                .filter_map(|&key| var(key).filter(|v| !v.is_empty()).map(|value| (key, value)))
                .collect(),
        )
    }

    pub(crate) fn text(&self, key: &str) -> Option<&str> {
        self.0.get(key)?.to_str()
    }

    pub(crate) fn path(&self, key: &str) -> Option<PathBuf> {
        self.0.get(key).map(PathBuf::from)
    }

    fn backend(&self) -> Backend {
        match self.0.contains_key("WAYLAND_DISPLAY") {
            false => Backend::X11,
            true if opted_in(self.text(ENABLE_WAYLAND_ENV)) => Backend::Wayland,
            true => Backend::XWayland,
        }
    }

    pub(crate) fn hyprland_dir(&self) -> Option<PathBuf> {
        let runtime = self.path("XDG_RUNTIME_DIR")?;
        let sig = self.text("HYPRLAND_INSTANCE_SIGNATURE")?;
        (runtime.is_absolute()
            && !matches!(sig, "." | "..")
            && sig
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')))
        .then(|| runtime.join("hypr").join(sig))
    }

    #[cfg(all(target_os = "linux", feature = "portal-input"))]
    pub(crate) fn libei_path(&self) -> anyhow::Result<Option<PathBuf>> {
        let Some(path) = self.path("LIBEI_SOCKET") else {
            return Ok(None);
        };
        if path.is_absolute() {
            return Ok(Some(path));
        }
        let runtime = self
            .path("XDG_RUNTIME_DIR")
            .filter(|d| d.is_absolute())
            .ok_or_else(|| {
                anyhow::anyhow!("relative EIS socket needs an absolute XDG_RUNTIME_DIR")
            })?;
        Ok(Some(runtime.join(path)))
    }

    // niri names its socket after the Wayland display and peer. Derive one
    // exact candidate once per generation. It still has to pass the same
    // peer check as an explicitly configured endpoint.
    #[cfg(target_os = "linux")]
    fn discover_niri(&mut self, peer: ProcessInstance) {
        use std::os::unix::fs::FileTypeExt;
        if self.0.contains_key("NIRI_SOCKET") {
            return;
        }
        let Some(runtime) = self.path("XDG_RUNTIME_DIR").filter(|dir| dir.is_absolute()) else {
            return;
        };
        let Some(display) = self.wayland_path() else {
            return;
        };
        let Some(name) = display.file_name() else {
            return;
        };
        let mut socket = OsString::from("niri.");
        socket.push(name);
        socket.push(format!(".{}.sock", peer.pid));
        let path = runtime.join(socket);
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            self.0.insert("NIRI_SOCKET", path.into_os_string());
        }
    }

    #[cfg(target_os = "linux")]
    fn ipc_path(&self, kind: Compositor) -> Option<PathBuf> {
        use Compositor::*;
        match kind {
            Sway => self.path("SWAYSOCK"),
            Niri => self.path("NIRI_SOCKET"),
            Umbriel => self.path("UMBRIEL_SOCKET"),
            Injected => self.path("CUA_INJECT_SOCKET"),
            Hyprland => Some(self.hyprland_dir()?.join(".socket.sock")),
            _ => None,
        }
        .filter(|path| path.is_absolute())
    }

    pub(crate) fn wayland_path(&self) -> Option<PathBuf> {
        let display = self.path("WAYLAND_DISPLAY")?;
        if display.is_absolute() {
            return Some(display);
        }
        let dir = self.path("XDG_RUNTIME_DIR")?;
        (dir.is_absolute() && display.file_name()? == display.as_os_str())
            .then(|| dir.join(display))
    }
}

pub struct LinuxSession {
    pub generation: u64,
    pub backend: Backend,
    pub compositor: Option<Compositor>,
    pub attestation: Attestation,
    pub(crate) endpoints: Endpoints,
    pub(crate) display_peer: Option<ProcessInstance>,
    /// Globals from the attested display's registry, without a second probe.
    pub(crate) protocols: std::collections::BTreeSet<String>,
}

impl LinuxSession {
    pub(crate) fn supports(&self, interface: &str) -> bool {
        self.protocols.contains(interface)
    }

    pub(crate) fn detect(generation: u64) -> Self {
        let endpoints = Endpoints::read(|key| std::env::var_os(key));
        let backend = endpoints.backend();
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut session = Self {
            generation,
            backend,
            compositor: (backend != Backend::X11).then_some(Compositor::Generic),
            attestation: Attestation::Unclaimed,
            endpoints,
            display_peer: None,
            protocols: Default::default(),
        };
        #[cfg(target_os = "linux")]
        if backend != Backend::X11 {
            attest::detect(&mut session);
        }
        session
    }

    #[cfg(test)]
    pub(crate) fn fixture(backend: Backend, compositor: Compositor) -> Self {
        Self {
            backend,
            compositor: (backend != Backend::X11).then_some(compositor),
            generation: 1,
            attestation: Attestation::Unclaimed,
            endpoints: Endpoints::default(),
            display_peer: None,
            protocols: Default::default(),
        }
    }

    pub fn native(&self) -> Option<Compositor> {
        (self.backend == Backend::Wayland)
            .then_some(self.compositor)
            .flatten()
    }

    pub fn unproven(&self) -> Option<&'static str> {
        match self.attestation {
            Attestation::Unproven { reason, .. } => Some(reason),
            _ => None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn owns(&self, compositor: Compositor, pid: u32) -> bool {
        self.compositor == Some(compositor)
            && matches!(self.attestation,
            Attestation::Proven {peer, ..} if peer.pid == pid && peer.alive())
    }

    /// Every new connection, including an event subscription, must still
    /// belong to this session's original Wayland peer.
    #[cfg(target_os = "linux")]
    pub(crate) fn connect_ipc(
        &self,
        kind: Compositor,
        timeout: Duration,
    ) -> Result<std::os::unix::net::UnixStream> {
        anyhow::ensure!(
            self.native() == Some(kind) && self.unproven().is_none(),
            "{} session unproven",
            kind.name()
        );
        let path = self
            .endpoints
            .ipc_path(kind)
            .context("missing compositor IPC socket")?;
        self.connect_peer(path, timeout)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn connect_peer(
        &self,
        path: PathBuf,
        timeout: Duration,
    ) -> Result<std::os::unix::net::UnixStream> {
        let socket = attest::connect(&path, timeout)?;
        self.verify_peer(socket.as_raw_fd())?;
        Ok(socket)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn verify_peer(&self, fd: std::os::fd::RawFd) -> anyhow::Result<()> {
        let expected = self
            .display_peer
            .ok_or_else(|| anyhow::anyhow!("desktop_unavailable: no Wayland peer"))?;
        anyhow::ensure!(
            attest::instance(fd) == Some(expected),
            "window_identity_stale: compositor process changed"
        );
        Ok(())
    }
}

pub fn current() -> Arc<LinuxSession> {
    runtime().session.clone()
}

pub fn backend() -> Backend {
    current().backend
}

pub fn native_is(compositor: Compositor) -> bool {
    current().native() == Some(compositor)
}

pub fn is_wayland() -> bool {
    backend() == Backend::Wayland
}

pub fn wayland_opted_in() -> bool {
    opted_in(current().endpoints.text(ENABLE_WAYLAND_ENV))
}

fn opted_in(value: Option<&str>) -> bool {
    value.is_some_and(|s| {
        let s = s.trim();
        !s.is_empty() && s != "0" && !s.eq_ignore_ascii_case("false")
    })
}

/// Whether this is a KDE Plasma session on X11, read fresh: an explicit
/// `XDG_SESSION_TYPE`, else `WAYLAND_DISPLAY` or `DISPLAY`, decides X11, and
/// any desktop-name variable or `KDE_FULL_SESSION` names KDE.
pub(crate) fn kde_x11() -> bool {
    kde_x11_from(|name| current().endpoints.0.get(name).cloned())
}

fn kde_x11_from(var: impl Fn(&str) -> Option<OsString>) -> bool {
    let text = |name| var(name).and_then(|value| value.into_string().ok());
    let set = |name| text(name).is_some_and(|value| !value.trim().is_empty());
    let session_type = text("XDG_SESSION_TYPE");
    let explicit_x11 = session_type
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("x11"));
    let explicit_wayland = session_type
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("wayland"));
    if explicit_wayland || (!explicit_x11 && set("WAYLAND_DISPLAY")) {
        return false;
    }
    let names_kde = |name| {
        text(name).is_some_and(|value| {
            value.split([':', ';', ',']).map(str::trim).any(|token| {
                token.eq_ignore_ascii_case("kde") || token.eq_ignore_ascii_case("plasma")
            })
        })
    };
    let kde = names_kde("XDG_CURRENT_DESKTOP")
        || names_kde("XDG_SESSION_DESKTOP")
        || names_kde("DESKTOP_SESSION")
        || text("KDE_FULL_SESSION").is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        });
    (explicit_x11 || set("DISPLAY")) && kde
}

// Replace the attestation and the route tables together. Calls keep the
// runtime alive through action recording, even across blocking workers.

use crate::routes::LinuxRoutes;
use std::sync::{PoisonError, RwLock};

pub(crate) struct LinuxRuntime {
    pub session: Arc<LinuxSession>,
    pub routes: Arc<LinuxRoutes>,
}

enum SessionState {
    Undetected,
    Active(Arc<LinuxRuntime>),
    Lost { generation: u64 },
}
static RUNTIME: RwLock<SessionState> = RwLock::new(SessionState::Undetected);

/// Event sources are generation-scoped. Holding the read lock until the
/// publication finishes orders the final event before retirement. A late
/// source can neither revive coverage nor disconnect its successor.
#[cfg(target_os = "linux")]
pub(crate) fn publish_event(
    generation: u64,
    event: Option<cua_driver_core::desktop_state::Event>,
) -> bool {
    let state = RUNTIME.read().unwrap_or_else(PoisonError::into_inner);
    if !matches!(&*state,SessionState::Active(rt) if rt.session.generation==generation) {
        return false;
    }
    if let Some(event) = event {
        cua_driver_core::desktop_state::desktop().publish(event);
    }
    true
}

/// Publish the session and route table atomically. A lost desktop is never
/// handed out again. Only the first observer builds its successor.
pub(crate) fn runtime() -> Arc<LinuxRuntime> {
    if let SessionState::Active(runtime) = &*RUNTIME.read().unwrap_or_else(PoisonError::into_inner)
    {
        return runtime.clone();
    }
    let mut state = RUNTIME.write().unwrap_or_else(PoisonError::into_inner);
    let generation = match &*state {
        SessionState::Active(runtime) => return runtime.clone(),
        SessionState::Undetected => 1,
        SessionState::Lost { generation } => generation + 1,
    };
    let session = Arc::new(LinuxSession::detect(generation));
    let routes = Arc::new(LinuxRoutes::new(&session));
    let runtime = Arc::new(LinuxRuntime { session, routes });
    *state = SessionState::Active(runtime.clone());
    runtime
}

#[cfg(target_os = "linux")]
fn retire(generation: u64) {
    let mut state = RUNTIME.write().unwrap_or_else(PoisonError::into_inner);
    if matches!(&*state,SessionState::Active(active) if active.session.generation==generation) {
        *state = SessionState::Lost { generation };
        use cua_driver_core::desktop_state::{desktop, Event};
        desktop().publish(Event::Disconnected);
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn reclassify() {
    let previous = match &*RUNTIME.read().unwrap_or_else(PoisonError::into_inner) {
        SessionState::Active(old) => Some(old.session.generation),
        _ => None,
    };
    if let Some(generation) = previous {
        retire(generation);
    }
    runtime();
}

#[cfg(target_os = "linux")]
impl LinuxRuntime {
    fn live(&self) -> bool {
        self.session.display_peer.is_none_or(|p| p.alive())
            && match self.session.attestation {
                Attestation::Proven { peer, .. } if Some(peer) != self.session.display_peer => {
                    peer.alive()
                }
                _ => true,
            }
    }

    pub(crate) fn admit_input(&self) -> anyhow::Result<()> {
        if self.session.native().is_some() {
            if let Some(reason) = self.session.unproven() {
                anyhow::bail!("foreground_unavailable: {reason}");
            }
            anyhow::ensure!(self.live(), "window_identity_stale: compositor has exited");
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn admit() -> anyhow::Result<Arc<dyn Send + Sync>> {
    let rt = runtime();
    if !rt.live() {
        retire(rt.session.generation);
        anyhow::bail!("desktop_unavailable: compositor exited, refresh window identities");
    }
    Ok(rt)
}

/// Bound the socket connection as well as protocol dispatch. Inherited
/// WAYLAND_SOCKET descriptors are deliberately unsupported here: adapters
/// open independent, attested connections for each observation.
#[cfg(target_os = "linux")]
pub(crate) fn wayland_connection_with_timeout(
    timeout: Duration,
) -> Result<wayland_client::Connection> {
    wayland_client::Connection::from_socket(wayland_socket_with_timeout(timeout)?)
        .context("Wayland connection failed")
}

/// A raw client socket to the `WAYLAND_DISPLAY` compositor, for a peer check
/// before a Wayland client (in or out of process) uses it.
#[cfg(target_os = "linux")]
pub(crate) fn wayland_socket_with_timeout(
    timeout: Duration,
) -> Result<std::os::unix::net::UnixStream> {
    if std::env::var_os("WAYLAND_SOCKET").is_some() {
        bail!("compositor observation requires a named WAYLAND_DISPLAY socket");
    }
    let session = current();
    let path = session
        .endpoints
        .wayland_path()
        .context("missing or invalid WAYLAND_DISPLAY")?;
    session.connect_peer(path, timeout)
}

#[cfg(target_os = "linux")]
mod attest {
    use super::*;
    use crate::proc_fs;
    use std::io::{self, ErrorKind};
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::{Duration, Instant};

    const PROBE: Duration = Duration::from_millis(700);

    impl ProcessInstance {
        pub(crate) fn read(pid: u32) -> Option<Self> {
            let proc = proc_fs::read_process_stat(pid).ok()??;
            (!matches!(proc.state, 'X' | 'Z')).then_some(Self {
                pid,
                start_time: proc.start_time,
            })
        }

        pub(crate) fn alive(self) -> bool {
            Self::read(self.pid) == Some(self)
        }
    }

    pub(super) fn instance(fd: RawFd) -> Option<ProcessInstance> {
        ProcessInstance::read(proc_fs::peer_pid(fd).ok()?.try_into().ok()?)
    }

    pub(super) fn connect(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
        if !path.is_absolute() {
            return Err(ErrorKind::InvalidInput.into());
        }
        if timeout.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        socket.connect_timeout(&socket2::SockAddr::unix(path)?, timeout)?;
        Ok(socket.into())
    }

    // Ignore only positive evidence of an unrelated inherited environment.
    // A timeout, inaccessible socket, or unknown peer remains a claim, so
    // it cannot silently open a different fallback route.
    fn unrelated(
        kind: Compositor,
        desktop: Option<&str>,
        display: Option<ProcessInstance>,
        probe: Result<ProcessInstance, ErrorKind>,
    ) -> bool {
        use Compositor::{Hyprland, Niri};
        let Some(display) = display else { return false };
        let declared = desktop.is_some_and(|names| {
            names
                .split(':')
                .any(|token| token.trim().eq_ignore_ascii_case(kind.name()))
        });
        match (kind, probe) {
            (Hyprland | Niri, Ok(owner)) => display != owner,
            (Hyprland | Niri, Err(ErrorKind::NotFound | ErrorKind::ConnectionRefused)) => !declared,
            _ => false,
        }
    }

    fn bus_owner(compositor: Compositor, deadline: Instant) -> Option<ProcessInstance> {
        let name = match compositor {
            Compositor::Mutter => "org.gnome.Shell",
            Compositor::KWin => "org.kde.KWin",
            _ => return None,
        };
        // This also runs inside Tokio tools. Own the bus executor, and ask
        // GetNameOwner only, which cannot auto-start a compositor or a helper.
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            runtime.block_on(async {
                tokio::time::timeout_at(deadline.into(), async {
                    let conn = zbus::Connection::session().await.ok()?;
                    let bus = zbus::fdo::DBusProxy::new(&conn).await.ok()?;
                    let owner = bus.get_name_owner(name.try_into().ok()?).await.ok()?;
                    let uid = bus
                        .get_connection_unix_user(owner.clone().into())
                        .await
                        .ok()?;
                    // SAFETY: getuid takes no arguments and has no side effects.
                    if uid != unsafe { libc::getuid() } {
                        return None;
                    }
                    let pid = bus
                        .get_connection_unix_process_id(owner.into())
                        .await
                        .ok()?;
                    ProcessInstance::read(pid)
                })
                .await
                .ok()
                .flatten()
            })
        })
        .join()
        .ok()
        .flatten()
    }

    fn wrapper_matches(
        peer: ProcessInstance,
        owner: ProcessInstance,
        parent: Option<u32>,
        system_wrapper: bool,
        system_kwin: bool,
    ) -> bool {
        system_wrapper
            && system_kwin
            && parent == Some(peer.pid)
            && peer.start_time <= owner.start_time
    }

    fn kwin_wrapper(peer: ProcessInstance, owner: ProcessInstance) -> bool {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", owner.pid)).unwrap_or_default();
        let parent = stat
            .rsplit_once(')')
            .and_then(|(_, s)| s.split_whitespace().nth(1)?.parse().ok());
        let wrapper = proc_fs::running_executable(peer.pid).is_some_and(|exe| {
            exe.is_system_program(&["kwin_wayland_wrapper", ".kwin_wayland_wrapper-wrapped"])
        });
        let kwin = proc_fs::running_executable(owner.pid)
            .is_some_and(|exe| exe.is_system_program(&["kwin_wayland", ".kwin_wayland-wrapped"]));
        wrapper_matches(peer, owner, parent, wrapper, kwin) && peer.alive() && owner.alive()
    }

    fn classify(
        display: Option<ProcessInstance>,
        claims: &[(Compositor, Option<ProcessInstance>, Proof)],
    ) -> (Compositor, Attestation) {
        let unproven = |reason| {
            (
                Compositor::Generic,
                Attestation::Unproven {
                    claimed: claims.first().map(|c| c.0),
                    reason,
                },
            )
        };
        let Some(display) = display else {
            return unproven("display_peer_unavailable");
        };
        let mut matches = claims.iter().filter_map(|&(kind, owner, by)| {
            let peer = owner?;
            (peer == display || by == Proof::KWinWrapper)
                .then_some((kind, Attestation::Proven { peer, by }))
        });
        match (matches.next(), matches.next()) {
            (Some(one), None) => one,
            (Some(_), Some(_)) => unproven("conflicting_compositor_claims"),
            _ if claims.is_empty() => (Compositor::Generic, Attestation::Unclaimed),
            _ => unproven("compositor_peer_mismatch"),
        }
    }

    pub(super) fn detect(session: &mut LinuxSession) {
        let endpoints = &mut session.endpoints;
        let deadline = Instant::now() + PROBE;
        let display = endpoints
            .wayland_path()
            .filter(|_| std::env::var_os("WAYLAND_SOCKET").is_none())
            .and_then(|path| connect(&path, PROBE).ok());
        let peer = display.as_ref().and_then(|s| instance(s.as_raw_fd()));
        if let Some(peer) = peer {
            endpoints.discover_niri(peer);
        }
        let mut claims = Vec::new();
        for (kind, key) in [
            (Compositor::Hyprland, "HYPRLAND_INSTANCE_SIGNATURE"),
            (Compositor::Sway, "SWAYSOCK"),
            (Compositor::Niri, "NIRI_SOCKET"),
            (Compositor::Umbriel, "UMBRIEL_SOCKET"),
            (Compositor::Injected, "CUA_INJECT_SOCKET"),
        ] {
            if !endpoints.0.contains_key(key) {
                continue;
            }
            let probe = endpoints
                .ipc_path(kind)
                .ok_or(ErrorKind::InvalidInput)
                .and_then(|path| {
                    connect(&path, deadline.saturating_duration_since(Instant::now()))
                        .map_err(|error| error.kind())
                })
                .and_then(|sock| instance(sock.as_raw_fd()).ok_or(ErrorKind::PermissionDenied));
            if !unrelated(kind, endpoints.text("XDG_CURRENT_DESKTOP"), peer, probe) {
                claims.push((kind, probe.ok(), Proof::Ipc));
            }
        }
        if let (Some(socket), Some(peer)) = (display, peer) {
            if let Ok(conn) = wayland_client::Connection::from_socket(socket) {
                match crate::wayland::logical_layout::identify(&conn, deadline) {
                    Ok((compositor, protocols)) => {
                        session.protocols = protocols;
                        if let Some(kind) = compositor {
                            let owner = bus_owner(kind, deadline);
                            let by = if kind == Compositor::KWin
                                && owner.is_some_and(|o| o != peer && kwin_wrapper(peer, o))
                            {
                                Proof::KWinWrapper
                            } else {
                                Proof::BusOwner
                            };
                            claims.push((kind, owner, by));
                        }
                    }
                    Err(_) if claims.is_empty() => {
                        session.display_peer = Some(peer);
                        session.attestation = Attestation::Unproven {
                            claimed: None,
                            reason: "display_probe_failed",
                        };
                        return;
                    }
                    Err(_) => {}
                }
            }
        }
        session.display_peer = peer;
        let (kind, proof) = classify(peer, &claims);
        session.compositor = Some(kind);
        session.attestation = proof;
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use Compositor::*;

        fn process(pid: u32) -> ProcessInstance {
            ProcessInstance {
                pid,
                start_time: u64::from(pid),
            }
        }

        #[test]
        fn a_wrapper_must_be_the_verified_parent_of_the_verified_bus_owner() {
            let peer = process(10);
            let owner = process(12);
            assert!(wrapper_matches(peer, owner, Some(10), true, true));
            for (parent, wrapper, kwin) in [
                (None, true, true),
                (Some(11), true, true),
                (Some(10), false, true),
                (Some(10), true, false),
            ] {
                assert!(!wrapper_matches(peer, owner, parent, wrapper, kwin));
            }
            assert!(!wrapper_matches(owner, peer, Some(12), true, true));
        }

        #[test]
        fn stale_inherited_conflicting_and_missing_peers_are_distinct() {
            let peer = Some(process(7));
            let other = Some(process(8));
            assert_eq!(classify(peer, &[]), (Generic, Attestation::Unclaimed));
            for kind in [Hyprland, Sway, Niri, Umbriel, Injected, Mutter, KWin] {
                let by = if matches!(kind, Mutter | KWin) {
                    Proof::BusOwner
                } else {
                    Proof::Ipc
                };
                assert_eq!(classify(peer, &[(kind, peer, by)]).0, kind);
                for stale in [
                    None,
                    other,
                    Some(ProcessInstance {
                        pid: 7,
                        start_time: 1,
                    }),
                ] {
                    assert!(matches!(
                        classify(peer, &[(kind, stale, by)]).1,
                        Attestation::Unproven { .. }
                    ));
                }
            }
            assert_eq!(
                classify(
                    peer,
                    &[(Hyprland, other, Proof::Ipc), (Niri, peer, Proof::Ipc)]
                )
                .0,
                Niri
            );
            assert!(matches!(
                classify(peer, &[(Sway, peer, Proof::Ipc), (Niri, peer, Proof::Ipc)]).1,
                Attestation::Unproven {
                    reason: "conflicting_compositor_claims",
                    ..
                }
            ));
            assert!(matches!(
                classify(None, &[]).1,
                Attestation::Unproven { .. }
            ));
        }

        #[test]
        fn only_stale_or_foreign_ipc_can_be_ignored_before_recognition() {
            let peer = Some(process(7));
            for kind in [Hyprland, Niri] {
                for stale in [ErrorKind::NotFound, ErrorKind::ConnectionRefused] {
                    for desktop in [None, Some("ubuntu:GNOME"), Some("sway")] {
                        assert!(unrelated(kind, desktop, peer, Err(stale)));
                    }
                    assert!(!unrelated(kind, Some(kind.name()), peer, Err(stale)));
                }
                assert!(!unrelated(kind, None, None, Ok(process(8))));
                assert!(!unrelated(kind, None, peer, Ok(process(7))));
                assert!(unrelated(kind, Some(kind.name()), peer, Ok(process(8))));
                for error in [
                    ErrorKind::InvalidInput,
                    ErrorKind::TimedOut,
                    ErrorKind::PermissionDenied,
                ] {
                    assert!(!unrelated(kind, None, peer, Err(error)));
                }
            }
            assert!(!unrelated(
                Hyprland,
                Some("wlroots: Hyprland "),
                peer,
                Err(ErrorKind::NotFound)
            ));
        }

        #[test]
        fn hyprland_stays_pinned_after_ipc_socket_loss() {
            use std::os::unix::net::UnixListener;
            const CHILD: &str = "CUA_TEST_HYPRLAND_SOCKET";
            if let Some(socket) = std::env::var_os(CHILD) {
                assert!(native_is(Hyprland));
                std::fs::remove_file(socket).unwrap();
                assert!(native_is(Hyprland));
                let err = crate::inventory::list(None).err().unwrap();
                assert!(
                    format!("{err:#}").contains("Hyprland window enumeration unavailable"),
                    "{err:#}"
                );
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let runtime = dir.path();
            let _display = UnixListener::bind(runtime.join("wayland-7")).unwrap();
            let ipc = runtime.join("hypr/live/.socket.sock");
            std::fs::create_dir_all(ipc.parent().unwrap()).unwrap();
            let _ipc = UnixListener::bind(&ipc).unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "session::attest::tests::hyprland_stays_pinned_after_ipc_socket_loss",
                ])
                .env_clear()
                .env("HOME", runtime)
                .env("XDG_RUNTIME_DIR", runtime)
                .env("CUA_DRIVER_RS_ENABLE_WAYLAND", "1")
                .env("WAYLAND_DISPLAY", "wayland-7")
                .env("HYPRLAND_INSTANCE_SIGNATURE", "live")
                .env(CHILD, &ipc);
            if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
                child.env("LD_LIBRARY_PATH", path);
            }
            let result = child.output().unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{result:?}"
            );
        }

        #[test]
        fn a_real_socket_peer_is_pinned_to_its_process_instance() {
            let (client, _server) = UnixStream::pair().unwrap();
            let proc = instance(client.as_raw_fd()).unwrap();
            assert_eq!(proc.pid, std::process::id());
            assert!(proc.alive());
            assert!(!ProcessInstance {
                start_time: 0,
                ..proc
            }
            .alive());
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod nested {
    //! A registry requesting isolation owns its compositor. Only the child's
    //! actual socket can make the session ready. Never fall back to the host.

    use super::{attest, ProcessInstance, ENABLE_WAYLAND_ENV};
    use anyhow::{bail, Context, Result};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::{mpsc, Arc, Mutex, Weak};
    use std::time::{Duration, Instant};

    const HOST: &[&str] = &[
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "NIRI_SOCKET",
        "SWAYSOCK",
        "UMBRIEL_SOCKET",
        "CUA_INJECT_SOCKET",
        "LIBEI_SOCKET",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_DESKTOP",
        "DESKTOP_SESSION",
        "KDE_FULL_SESSION",
    ];

    pub(crate) struct NestedSession {
        peer: ProcessInstance,
        socket: PathBuf,
        stop: mpsc::Sender<()>,
        owner: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for NestedSession {
        fn drop(&mut self) {
            let _ = self.stop.send(());
            if let Some(handle) = self.owner.take() {
                let _ = handle.join();
            }
            if let Some(dir) = self.socket.parent() {
                let marker = dir.join(".cua-nested-display");
                if std::fs::read_to_string(&marker)
                    .is_ok_and(|s| self.socket.file_name() == Some(s.as_ref()))
                {
                    let _ = std::fs::remove_file(marker);
                }
            }
        }
    }

    impl NestedSession {
        pub(crate) fn check(&self) -> Result<()> {
            if !self.peer.alive()
                || attest::connect(&self.socket, Duration::from_millis(150))
                    .ok()
                    .and_then(|s| attest::instance(s.as_raw_fd()))
                    != Some(self.peer)
            {
                bail!("nested compositor lost");
            }
            Ok(())
        }
    }

    fn socket_of_child(
        dir: &Path,
        child: &mut Child,
        deadline: Instant,
    ) -> Result<(ProcessInstance, PathBuf)> {
        let peer =
            ProcessInstance::read(child.id()).context("nested compositor exited at launch")?;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                bail!("nested compositor exited: {status}");
            }
            for entry in std::fs::read_dir(dir)?.flatten() {
                let name = entry.file_name();
                if !name
                    .to_str()
                    .and_then(|s| s.strip_prefix("wayland-"))
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                {
                    continue;
                }
                let timeout = Duration::from_millis(50)
                    .min(deadline.saturating_duration_since(Instant::now()));
                if attest::connect(&entry.path(), timeout)
                    .ok()
                    .and_then(|s| attest::instance(s.as_raw_fd()))
                    == Some(peer)
                {
                    return Ok((peer, entry.path()));
                }
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        bail!("timed out waiting for the nested compositor's socket")
    }

    /// The owner thread alone moves the child between states. Leaving either
    /// live state always reaps the process, including a failed readiness reply.
    enum ChildState {
        Starting(OwnedChild),
        Active(OwnedChild),
        Stopped,
        Failed(anyhow::Error),
    }

    struct OwnedChild(Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl ChildState {
        fn start(cmd: &mut Command) -> Self {
            match cmd.spawn().context("nested compositor spawn failed") {
                Ok(child) => Self::Starting(OwnedChild(child)),
                Err(error) => Self::Failed(error),
            }
        }
        fn run(
            self,
            dir: &Path,
            deadline: Instant,
            started: mpsc::SyncSender<Result<(ProcessInstance, PathBuf)>>,
            stop: mpsc::Receiver<()>,
        ) {
            let mut state = self;
            loop {
                state = match state {
                    Self::Starting(mut child) => match socket_of_child(dir, &mut child.0, deadline)
                    {
                        Ok(address) => match started.send(Ok(address)) {
                            Ok(()) => Self::Active(child),
                            Err(_) => Self::Stopped,
                        },
                        Err(error) => Self::Failed(error),
                    },
                    Self::Active(mut child) => {
                        match stop.recv_timeout(Duration::from_millis(250)) {
                            Err(mpsc::RecvTimeoutError::Timeout) => match child.0.try_wait() {
                                Ok(None) => Self::Active(child),
                                Ok(Some(_)) | Err(_) => Self::Stopped,
                            },
                            _ => Self::Stopped,
                        }
                    }
                    Self::Stopped => break,
                    Self::Failed(error) => {
                        let _ = started.send(Err(error));
                        break;
                    }
                };
            }
        }
    }

    fn launch(dir: PathBuf, mut command: Command, timeout: Duration) -> Result<NestedSession> {
        let (started, ready) = mpsc::sync_channel(1);
        let (stop, stopped) = mpsc::channel();
        let owner = std::thread::Builder::new()
            .name("cua-nested-compositor".into())
            .spawn(move || {
                // Linux associates PDEATHSIG with the spawning *thread*. This owner
                // stays alive until the last registry drops or the compositor exits.
                let parent = std::process::id();
                // SAFETY: both syscalls are async-signal-safe, without allocation.
                unsafe {
                    command.pre_exec(move || {
                        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        if libc::getppid() as u32 != parent {
                            return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                        }
                        Ok(())
                    });
                }
                ChildState::start(&mut command).run(
                    &dir,
                    Instant::now() + timeout,
                    started,
                    stopped,
                );
            })?;
        match ready.recv()? {
            Ok((peer, socket)) => Ok(NestedSession {
                peer,
                socket,
                stop,
                owner: Some(owner),
            }),
            Err(e) => {
                let _ = owner.join();
                Err(e)
            }
        }
    }

    static ACTIVE: Mutex<Weak<NestedSession>> = Mutex::new(Weak::new());

    pub(crate) fn acquire() -> Result<Option<Arc<NestedSession>>> {
        if std::env::var_os("CUA_WAYLAND_NEST").is_none() {
            return Ok(None);
        }
        let mut active = ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(nested) = active.upgrade() {
            nested.check()?;
            return Ok(Some(nested));
        }
        let mut command = Command::new(
            std::env::var_os("CUA_WAYLAND_NEST_COMPOSITOR").unwrap_or_else(|| "labwc".into()),
        );
        for key in HOST {
            command.env_remove(key);
            std::env::remove_var(key);
        }
        command
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_RENDERER_ALLOW_SOFTWARE", "1")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_HEADLESS_OUTPUTS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Keep even consumers that run before the registry guard off the host.
        std::env::set_var("WAYLAND_DISPLAY", "/dev/null");
        std::env::set_var(ENABLE_WAYLAND_ENV, "1");
        let result = (|| -> Result<_> {
            let dir = PathBuf::from(
                std::env::var_os("XDG_RUNTIME_DIR")
                    .context("missing XDG_RUNTIME_DIR for nesting")?,
            );
            anyhow::ensure!(dir.is_absolute(), "XDG_RUNTIME_DIR must be absolute");
            let nested = Arc::new(launch(dir.clone(), command, Duration::from_secs(15))?);
            let name = nested.socket.file_name().unwrap();
            std::env::set_var("WAYLAND_DISPLAY", name);
            let marker = dir.join(".cua-nested-display");
            if !marker.is_symlink() {
                let _ = std::fs::write(marker, name.as_encoded_bytes());
            }
            *active = Arc::downgrade(&nested);
            Ok(Some(nested))
        })();
        super::reclassify();
        result
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn failed_start_and_unrelated_socket_never_select_the_host() {
            let dir = tempfile::tempdir().unwrap();
            let listener =
                std::os::unix::net::UnixListener::bind(dir.path().join("wayland-7")).unwrap();
            listener.set_nonblocking(true).unwrap();
            let timeout = Duration::from_millis(100);
            assert!(launch(
                dir.path().to_owned(),
                Command::new(dir.path().join("absent")),
                timeout
            )
            .is_err());
            let mut command = Command::new("sleep");
            command.arg("10");
            assert!(launch(dir.path().to_owned(), command, timeout)
                .err()
                .unwrap()
                .to_string()
                .contains("timed out"));
            assert!(listener.accept().is_ok());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn backend_selection_is_independent_of_compositor_claims() {
        for (display, flag, expected) in [
            ("", "1", Backend::X11),
            ("wayland-1", "", Backend::XWayland),
            ("wayland-1", " 0 ", Backend::XWayland),
            ("wayland-1", "False", Backend::XWayland),
            ("wayland-1", "1", Backend::Wayland),
        ] {
            let endpoints = Endpoints::read(env(&[
                ("WAYLAND_DISPLAY", display),
                (ENABLE_WAYLAND_ENV, flag),
                ("NIRI_SOCKET", "/run/niri"),
                ("HYPRLAND_INSTANCE_SIGNATURE", "abc"),
            ]));
            assert_eq!(endpoints.backend(), expected);
        }
    }

    #[test]
    fn display_and_hyprland_paths_are_bounded_to_the_runtime_directory() {
        for name in ["../outside", "..", "abc/def"] {
            let endpoints = Endpoints::read(env(&[
                ("WAYLAND_DISPLAY", name),
                ("HYPRLAND_INSTANCE_SIGNATURE", name),
                ("XDG_RUNTIME_DIR", "/run/user/42"),
            ]));
            assert!(endpoints.wayland_path().is_none());
            assert!(endpoints.hyprland_dir().is_none());
        }
    }

    #[test]
    fn kde_on_x11_is_named_by_any_desktop_variable_unless_the_session_is_wayland() {
        let kde_x11 = |vars: &[(&str, &str)]| kde_x11_from(env(vars));
        let table: &[(&[(&str, &str)], bool)] = &[
            (
                &[
                    ("XDG_SESSION_TYPE", "x11"),
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("DISPLAY", ":0"),
                ],
                true,
            ),
            (
                &[
                    ("XDG_SESSION_TYPE", "x11"),
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("DISPLAY", ":0"),
                    ("WAYLAND_DISPLAY", "wayland-0"),
                ],
                true,
            ),
            (
                &[
                    ("XDG_SESSION_DESKTOP", "plasma"),
                    ("KDE_FULL_SESSION", "true"),
                    ("DISPLAY", ":1"),
                ],
                true,
            ),
            (
                &[("DESKTOP_SESSION", "ubuntu;KDE"), ("DISPLAY", ":0")],
                true,
            ),
            (&[("KDE_FULL_SESSION", " Yes "), ("DISPLAY", ":0")], true),
            (
                &[
                    ("XDG_SESSION_TYPE", "wayland"),
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("KDE_FULL_SESSION", "true"),
                    ("DISPLAY", ":0"),
                ],
                false,
            ),
            (
                &[
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("DISPLAY", ":0"),
                    ("WAYLAND_DISPLAY", "wayland-0"),
                ],
                false,
            ),
            (
                &[
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("DISPLAY", ":0"),
                    ("WAYLAND_DISPLAY", " "),
                ],
                true,
            ),
            (
                &[
                    ("XDG_SESSION_TYPE", "x11"),
                    ("XDG_CURRENT_DESKTOP", "GNOME"),
                    ("DISPLAY", ":0"),
                ],
                false,
            ),
            (&[("XDG_CURRENT_DESKTOP", "KDE")], false),
            (
                &[("XDG_SESSION_TYPE", "x11"), ("XDG_CURRENT_DESKTOP", "KDE")],
                true,
            ),
            (&[("KDE_FULL_SESSION", "0"), ("DISPLAY", ":0")], false),
        ];
        for (vars, expected) in table {
            assert_eq!(kde_x11(vars), *expected, "{vars:?}");
        }
    }

    #[test]
    fn only_a_non_false_value_opts_into_native_wayland() {
        for (value, expected) in [
            (None, false),
            (Some(""), false),
            (Some(" 0 "), false),
            (Some("FALSE"), false),
            (Some("1"), true),
            (Some("yes"), true),
        ] {
            assert_eq!(opted_in(value), expected, "{value:?}");
        }
    }
}

/// Process-environment overrides for unit tests. Every lib test that changes
/// display variables must go through [`test_env::unreachable_x11_display`] so
/// writers are serialized and the prior values are restored even on panic.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod test_env {
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    static X11_FOCUS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Serialize live-X11 unit tests that share the process `DISPLAY` and
    /// mutate input focus, window mapping, or root EWMH properties.
    pub(crate) fn x11_focus_lock() -> &'static tokio::sync::Mutex<()> {
        &X11_FOCUS_LOCK
    }

    pub(crate) struct DisplayOverride {
        display: Option<OsString>,
        wayland_display: Option<OsString>,
        _lock: MutexGuard<'static, ()>,
    }

    /// Keep snapshot fixtures on one desktop generation across a test.
    pub(crate) fn stable_session() -> MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Point `DISPLAY` at a server that cannot exist and hide
    /// `WAYLAND_DISPLAY`, so the X11 path is taken and its connect fails
    /// regardless of the host session.
    pub(crate) fn unreachable_x11_display() -> DisplayOverride {
        x11_display(":9999999")
    }

    /// Point `DISPLAY` at `display` and hide `WAYLAND_DISPLAY`.
    pub(crate) fn x11_display(display: &str) -> DisplayOverride {
        let lock = stable_session();
        let guard = DisplayOverride {
            display: std::env::var_os("DISPLAY"),
            wayland_display: std::env::var_os("WAYLAND_DISPLAY"),
            _lock: lock,
        };
        std::env::set_var("DISPLAY", display);
        std::env::remove_var("WAYLAND_DISPLAY");
        crate::session::reclassify();
        guard
    }

    impl Drop for DisplayOverride {
        fn drop(&mut self) {
            for (name, value) in [
                ("DISPLAY", self.display.take()),
                ("WAYLAND_DISPLAY", self.wayland_display.take()),
            ] {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
            crate::session::reclassify();
        }
    }
}
