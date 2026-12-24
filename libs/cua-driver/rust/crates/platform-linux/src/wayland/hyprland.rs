// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Read-only Hyprland identity and geometry, adapted from #3052.
//!
//! Native IDs are full compositor addresses, never title matches or truncated
//! protocol object IDs. IPC and capture must belong to the same compositor.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::compositor_peer::{
    peer_pid, wayland_connection_with_timeout, wayland_socket_with_timeout,
};

const IPC_SOCKET: &str = ".socket.sock";
const QUERY_TIMEOUT: Duration = Duration::from_secs(1);
const QUERY_TOTAL_TIMEOUT: Duration = Duration::from_secs(3);
const QUERY_RETRY_BACKOFF: Duration = Duration::from_millis(50);
const QUERY_MAX_ATTEMPTS: usize = 2;
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;
const MAX_LOGICAL_PIXELS: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Workspace {
    /// Hyprland 0.57.0 omits `id` from an unused `specialWorkspace`
    /// (`{"address":"","type":"","name":""}`), which used to fail the whole
    /// `j/monitors` reply. An absent id reads as 0, the value the visible-set
    /// filter already treats as "not a live workspace".
    #[serde(default)]
    id: i64,
}

#[derive(Clone, Debug, Deserialize)]
struct Client {
    address: String,
    mapped: bool,
    hidden: bool,
    pid: i64,
    title: String,
    class: String,
    at: [i32; 2],
    size: [i32; 2],
    workspace: Workspace,
    /// Id of the output the client is on (`j/monitors` `id`).
    #[serde(default)]
    monitor: Option<i64>,
    /// Absent on compositors that do not report it; never read as native.
    #[serde(default)]
    xwayland: Option<bool>,
    /// 0 is the focused client; larger is longer ago. Absent on old builds,
    /// read as -1, Hyprland's own "not in the focus history".
    #[serde(rename = "focusHistoryID", default = "not_in_focus_history")]
    focus_history: i64,
}

#[derive(Deserialize)]
struct Monitor {
    #[serde(rename = "activeWorkspace")]
    active_workspace: Workspace,
    #[serde(rename = "specialWorkspace")]
    special_workspace: Workspace,
    /// A monitor in DPMS standby still owns its workspaces, but nothing on it
    /// is visible to the user.
    #[serde(rename = "dpmsStatus", default = "powered_by_default")]
    dpms_status: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct DisplayMonitor {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    name: String,
    width: u32,
    height: u32,
    scale: f64,
    x: i32,
    y: i32,
    transform: u32,
    #[serde(default)]
    disabled: bool,
    #[serde(rename = "dpmsStatus", default = "powered_by_default")]
    dpms_status: bool,
    /// Name of the output this one mirrors, or `"none"`.
    #[serde(rename = "mirrorOf", default)]
    mirror_of: String,
}

fn powered_by_default() -> bool {
    true
}

fn not_in_focus_history() -> i64 {
    -1
}

impl DisplayMonitor {
    /// A mirror repeats another output's content and has no area of its own
    /// in the layout.
    fn in_layout(&self) -> bool {
        !self.disabled && matches!(self.mirror_of.as_str(), "" | "none")
    }

    /// In the layout and not in DPMS standby: the user can actually see it.
    fn powered(&self) -> bool {
        self.in_layout() && self.dpms_status
    }

    fn display_name(&self) -> &str {
        if self.name.is_empty() {
            "<unnamed>"
        } else {
            &self.name
        }
    }

    /// The output mode divided by its scale, rounded as Hyprland rounds its
    /// logical monitor size. Window geometry and the layout use this size.
    /// Hyprland reports the mode in the panel's native orientation; odd
    /// `wl_output` transforms (`1`, `3`, `5`, `7` — quarter turns, with or
    /// without a flip) swap the logical axes. Values outside `0..=7` refuse.
    fn logical_size(&self) -> Result<(u32, u32)> {
        if !self.scale.is_finite() || self.scale <= 0.0 {
            bail!("invalid Hyprland display scale");
        }
        if self.transform > 7 {
            bail!(
                "Hyprland output {} has unsupported transform {} (expected 0..=7)",
                self.display_name(),
                self.transform,
            );
        }
        if !valid_dimensions(self.width, self.height) {
            bail!("invalid Hyprland display dimensions");
        }
        let (width, height) = super::logical_output_size((self.width, self.height), self.transform);
        let logical_width = (f64::from(width) / self.scale).round();
        let logical_height = (f64::from(height) / self.scale).round();
        if !logical_width.is_finite()
            || !logical_height.is_finite()
            || logical_width < 1.0
            || logical_height < 1.0
            || logical_width > f64::from(u32::MAX)
            || logical_height > f64::from(u32::MAX)
        {
            bail!("invalid Hyprland logical display dimensions");
        }
        let (logical_width, logical_height) = (logical_width as u32, logical_height as u32);
        if !valid_dimensions(logical_width, logical_height) {
            bail!("invalid Hyprland logical display dimensions");
        }
        Ok((logical_width, logical_height))
    }
}

/// One output's logical rectangle in Hyprland layout coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameOutput {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// The desktop action frame: the bounding box of every powered output
/// (enabled and not in DPMS standby), in logical Hyprland layout coordinates.
/// Desktop-scope screenshots, sizes and actions all use this frame, with
/// frame pixel (0, 0) at layout point (`x`, `y`). It is re-derived from the
/// compositor on every call, so monitors turned on or off take effect
/// immediately.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopFrame {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Output scale reported with the frame: the largest scale among its
    /// outputs, so a single output reports its own scale.
    pub scale: f64,
    pub outputs: Vec<FrameOutput>,
}

impl DesktopFrame {
    pub fn to_layout(&self, x: i32, y: i32) -> (i32, i32) {
        (self.x.saturating_add(x), self.y.saturating_add(y))
    }

    pub fn from_layout(&self, x: i32, y: i32) -> (i32, i32) {
        (x.saturating_sub(self.x), y.saturating_sub(self.y))
    }

    /// Whether a layout point lies on one of the frame's outputs. With
    /// several outputs the frame's bounding box can include gaps and outputs
    /// in standby, where the compositor would move the pointer to some other
    /// output edge instead of the point the caller saw.
    pub fn output_contains_layout(&self, x: i32, y: i32) -> bool {
        self.outputs.iter().any(|o| {
            let (x, y) = (i64::from(x), i64::from(y));
            x >= i64::from(o.x)
                && y >= i64::from(o.y)
                && x < i64::from(o.x) + i64::from(o.width)
                && y < i64::from(o.y) + i64::from(o.height)
        })
    }

    /// Move window geometry from layout coordinates into this frame, so it
    /// shares an origin with a screenshot of the frame. A window with no
    /// geometry (the compositor did not report one) has nothing to move.
    pub fn rebase_windows(&self, windows: &mut [crate::x11::WindowInfo]) {
        for window in windows.iter_mut().filter(|w| w.width > 0 && w.height > 0) {
            (window.x, window.y) = self.from_layout(window.x, window.y);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub address: u64,
    pub pid: u32,
    pub title: String,
    pub app_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub workspace: i64,
    /// Id of the output Hyprland puts the window on, when it reports one.
    pub monitor: Option<i64>,
    pub visible: bool,
    /// `Some(true)` for XWayland, `Some(false)` for native Wayland, `None`
    /// when the compositor did not report the flag.
    pub xwayland: Option<bool>,
    hidden: bool,
    /// Focus recency (0 = focused); the closest thing to z-order Hyprland
    /// exposes.
    pub focus_order: i64,
}

static RECOGNIZED: OnceLock<()> = OnceLock::new();
static UNRELATED: OnceLock<()> = OnceLock::new();

#[derive(Debug, PartialEq, Eq)]
enum SessionProbe {
    Hyprland(libc::pid_t),
    Unknown,
    Unrelated,
}

fn is_hyprland_desktop() -> bool {
    desktop_names_hyprland(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref())
}

fn desktop_names_hyprland(desktops: Option<&str>) -> bool {
    desktops.is_some_and(|desktops| {
        desktops
            .split(':')
            .any(|desktop| desktop.trim().eq_ignore_ascii_case("hyprland"))
    })
}

fn classify_session_probe(
    declared_hyprland: bool,
    ipc_peer: std::result::Result<libc::pid_t, Option<io::ErrorKind>>,
    wayland_peer: Option<libc::pid_t>,
) -> SessionProbe {
    match ipc_peer {
        Ok(ipc) => match wayland_peer {
            Some(wayland) if ipc == wayland => SessionProbe::Hyprland(ipc),
            // Two live sockets served by different processes prove the
            // signature came from another compositor (for example a host
            // Hyprland around a nested session), even if XDG_CURRENT_DESKTOP
            // was inherited.
            Some(_) => SessionProbe::Unrelated,
            None => SessionProbe::Unknown,
        },
        Err(Some(io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused))
            if !declared_hyprland =>
        {
            SessionProbe::Unrelated
        }
        Err(_) => SessionProbe::Unknown,
    }
}

/// Whether this session is Hyprland. Attests once that the Hyprland IPC socket
/// and `WAYLAND_DISPLAY` are served by the same compositor process so a stale
/// or inherited `HYPRLAND_INSTANCE_SIGNATURE` does not hijack or hard-error a
/// different Wayland compositor. Once recognised, stays `true` so later socket
/// loss or peer mismatch fails closed.
pub fn is_session() -> bool {
    if crate::desktop::desktop().compositor() != Some(crate::desktop::Compositor::Hyprland) {
        return false;
    }
    if RECOGNIZED.get().is_some() {
        return true;
    }
    if UNRELATED.get().is_some() {
        return false;
    }
    let deadline = crate::interaction::operation_deadline(QUERY_TIMEOUT);
    let ipc_peer = match connect_instance(deadline, None) {
        Ok(instance) => peer_pid(instance.ipc.as_raw_fd()).map_err(|_| None),
        Err(error) => Err(error.downcast_ref::<io::Error>().map(io::Error::kind)),
    };
    let wayland_peer = ipc_peer.ok().and_then(|_| wayland_peer_pid(deadline).ok());
    match classify_session_probe(is_hyprland_desktop(), ipc_peer, wayland_peer) {
        SessionProbe::Hyprland(pid) => {
            let _ = RECOGNIZED.set(());
            tracing::info!(pid, "Hyprland session recognised");
            true
        }
        SessionProbe::Unrelated => {
            tracing::warn!(
                "HYPRLAND_INSTANCE_SIGNATURE does not match this Wayland session; ignoring Hyprland adapter"
            );
            let _ = UNRELATED.set(());
            false
        }
        SessionProbe::Unknown => {
            tracing::warn!("Hyprland session probe inconclusive; keeping Hyprland adapter active");
            true
        }
    }
}

pub(super) fn ipc_path() -> Result<PathBuf> {
    Ok(configured_instance_dir()?.join(IPC_SOCKET))
}

fn runtime_dir() -> Result<PathBuf> {
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("missing XDG_RUNTIME_DIR")?);
    if !runtime.is_absolute() {
        bail!("XDG_RUNTIME_DIR must be absolute");
    }
    Ok(runtime)
}

fn is_valid_instance_signature(signature: &str) -> bool {
    !signature.is_empty()
        && signature
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The directory `HYPRLAND_INSTANCE_SIGNATURE` names.
fn configured_instance_dir() -> Result<PathBuf> {
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .context("missing HYPRLAND_INSTANCE_SIGNATURE")?;
    if !is_valid_instance_signature(&signature) {
        bail!("invalid Hyprland instance signature");
    }
    Ok(runtime_dir()?.join("hypr").join(signature))
}

/// Every directory under `runtime` that holds a Hyprland IPC socket, live or
/// not. Symlinks are skipped.
fn instance_dirs(runtime: &Path) -> Vec<PathBuf> {
    let hypr = runtime.join("hypr");
    if !std::fs::symlink_metadata(&hypr).is_ok_and(|metadata| metadata.is_dir()) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(hypr) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(is_valid_instance_signature)
        })
        .map(|entry| entry.path())
        .filter(|dir| {
            std::fs::symlink_metadata(dir.join(IPC_SOCKET))
                .is_ok_and(|metadata| metadata.file_type().is_socket())
        })
        .collect()
}

fn connect_unix_with_timeout(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    let addr = socket2::SockAddr::unix(path)?;
    socket.connect_timeout(&addr, timeout)?;
    Ok(socket.into())
}

/// The process serving `WAYLAND_DISPLAY`.
fn wayland_peer_pid(deadline: Instant) -> Result<libc::pid_t> {
    let wayland = wayland_socket_with_timeout(query_time_remaining(deadline)?)?;
    peer_pid(wayland.as_raw_fd())
}

/// A Hyprland instance: its directory and a connection to its IPC socket.
#[derive(Debug)]
struct Instance {
    dir: PathBuf,
    ipc: UnixStream,
}

/// The instance under `runtime` whose process also serves `WAYLAND_DISPLAY`.
/// Any other candidate is skipped, whatever its error; only running out of time
/// fails the scan.
fn scan_instances(
    runtime: &Path,
    deadline: Instant,
    wayland_peer: Option<libc::pid_t>,
) -> Result<Option<Instance>> {
    if let Some(wayland_peer) = wayland_peer.or_else(|| wayland_peer_pid(deadline).ok()) {
        for dir in instance_dirs(runtime) {
            let timeout = query_time_remaining(deadline)?;
            let Ok(ipc) = connect_unix_with_timeout(&dir.join(IPC_SOCKET), timeout) else {
                continue;
            };
            if peer_pid(ipc.as_raw_fd()).is_ok_and(|peer| peer == wayland_peer) {
                return Ok(Some(Instance { dir, ipc }));
            }
        }
    }
    query_time_remaining(deadline)?;
    Ok(None)
}

/// Connect to the configured signature's instance or, when the signature is
/// unset or its IPC socket is gone, to the instance serving `WAYLAND_DISPLAY`,
/// whose peer is `wayland_peer` if the caller already knows it. The configured
/// instance's peer is left for the caller to attest.
fn connect_instance(deadline: Instant, wayland_peer: Option<libc::pid_t>) -> Result<Instance> {
    let unavailable = if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
        .is_none_or(|signature| signature.is_empty())
    {
        anyhow::Error::new(io::Error::new(
            io::ErrorKind::NotFound,
            "missing HYPRLAND_INSTANCE_SIGNATURE and no Hyprland instance serves WAYLAND_DISPLAY",
        ))
    } else {
        let dir = configured_instance_dir()?;
        let path = dir.join(IPC_SOCKET);
        match connect_unix_with_timeout(&path, query_time_remaining(deadline)?) {
            Ok(ipc) => return Ok(Instance { dir, ipc }),
            Err(error) => {
                let gone = matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                );
                let error = anyhow::Error::new(error).context(format!(
                    "could not connect to Hyprland IPC socket {}",
                    path.display()
                ));
                if !gone {
                    return Err(error);
                }
                error
            }
        }
    };
    scan_instances(&runtime_dir()?, deadline, wayland_peer)?.ok_or(unavailable)
}

/// The directory of this session's instance, which also holds the input
/// plugin's sockets.
pub(super) fn instance_dir() -> Result<PathBuf> {
    let deadline = crate::interaction::operation_deadline(QUERY_TIMEOUT);
    match connect_instance(deadline, None) {
        Ok(instance) => Ok(instance.dir),
        // Without a recovered instance the configured one stands: input to a
        // busy compositor must fail its attestation, not look unavailable and
        // take another route.
        Err(error) => configured_instance_dir().map_err(|_| error),
    }
}

/// Whether a scan finds the Hyprland instance serving `WAYLAND_DISPLAY`. Not
/// capped by the current action: the caller keeps the answer for the life of
/// the process, so an action short of time must not decide it.
pub(crate) fn serves_wayland_display() -> bool {
    runtime_dir()
        .and_then(|runtime| scan_instances(&runtime, Instant::now() + QUERY_TIMEOUT, None))
        .is_ok_and(|found| found.is_some())
}

/// An IPC connection served by `wayland_peer`, the process behind the caller's
/// Wayland connection.
fn attested_ipc_connection(deadline: Instant, wayland_peer: libc::pid_t) -> Result<UnixStream> {
    let ipc = connect_instance(deadline, Some(wayland_peer))?.ipc;
    if peer_pid(ipc.as_raw_fd())? != wayland_peer {
        bail!("Hyprland IPC and WAYLAND_DISPLAY name different compositor processes");
    }
    Ok(ipc)
}

/// Bound the socket connection as well as protocol dispatch. Inherited
/// WAYLAND_SOCKET descriptors are deliberately unsupported here: this adapter
/// opens independent, attested connections for each observation.
pub(super) fn wayland_connection() -> Result<wayland_client::Connection> {
    wayland_connection_with_timeout(action_capped(QUERY_TIMEOUT)?)
}

/// Bind the Wayland connection to the IPC compositor before accepting pixels.
pub(super) fn verify_capture_peer(connection: &wayland_client::Connection) -> Result<()> {
    let deadline = crate::interaction::operation_deadline(QUERY_TIMEOUT);
    let wayland_peer = peer_pid(connection.backend().poll_fd().as_raw_fd())?;
    attested_ipc_connection(deadline, wayland_peer).map(drop)
}

fn query<T: serde::de::DeserializeOwned>(command: &str) -> Result<T> {
    let mut expected_peer = None;
    query_with(
        command,
        QUERY_TIMEOUT,
        QUERY_TOTAL_TIMEOUT,
        QUERY_RETRY_BACKOFF,
        |deadline| {
            // Re-attest both sockets on every try: a stale inherited instance
            // signature must not supply geometry for a different nested
            // desktop. Validate and open WAYLAND_DISPLAY first so a missing,
            // empty, invalid, or unreachable WAYLAND_DISPLAY is reported
            // directly instead of being masked by a missing IPC socket.
            let wayland = wayland_connection_with_timeout(query_time_remaining(deadline)?)?;
            let peer = peer_pid(wayland.backend().poll_fd().as_raw_fd())?;
            let ipc = attested_ipc_connection(deadline, peer)?;
            if expected_peer.is_some_and(|expected| expected != peer) {
                bail!("Hyprland compositor changed during observation retry");
            }
            expected_peer = Some(peer);
            Ok(ipc)
        },
    )
}

/// What is left of `cap` once capped by the action's deadline.
fn action_capped(cap: Duration) -> Result<Duration> {
    query_time_remaining(crate::interaction::operation_deadline(cap))
}

fn query_time_remaining(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "Hyprland IPC query timed out").into());
    }
    Ok(remaining)
}

fn is_query_timeout(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    })
}

/// Retry only a timed-out observation, never an action or an identity failure.
/// Each attempt discards all previous bytes and opens newly attested sockets.
fn query_with<T: serde::de::DeserializeOwned>(
    command: &str,
    per_attempt: Duration,
    total: Duration,
    backoff: Duration,
    mut connect: impl FnMut(Instant) -> Result<UnixStream>,
) -> Result<T> {
    let deadline = crate::interaction::operation_deadline(total);
    // Keep this a closed list: a generic "j/" prefix also admits JSON-formatted
    // dispatch commands. JSON output does not imply a read-only operation.
    let read_only = matches!(
        command,
        "j/monitors" | "j/clients" | "j/activewindow" | "j/cursorpos" | "j/locked"
    );
    for attempt in 1..=QUERY_MAX_ATTEMPTS {
        query_time_remaining(deadline)?;
        let attempt_deadline = deadline.min(Instant::now() + per_attempt);
        // Connection and peer-attestation errors are permanent. Only read-only
        // request/reply timeouts below are eligible for a new query.
        let mut ipc = connect(attempt_deadline)?;
        let reply = query_time_remaining(attempt_deadline)
            .and_then(|remaining| read_reply(&mut ipc, command.as_bytes(), remaining));
        match reply {
            Ok(bytes) => {
                return serde_json::from_slice(&bytes).context("invalid Hyprland IPC JSON")
            }
            Err(error) => {
                if !read_only
                    || !is_query_timeout(&error)
                    || attempt == QUERY_MAX_ATTEMPTS
                    || deadline.saturating_duration_since(Instant::now()) <= backoff
                {
                    return Err(error).with_context(|| {
                        format!("Hyprland IPC observation failed after {attempt} attempt(s)")
                    });
                }
                drop(ipc);
                tracing::warn!(
                    command,
                    attempt,
                    "Hyprland IPC observation timed out; retrying on a fresh connection"
                );
                crate::interaction::pause(backoff);
            }
        }
    }
    unreachable!("the final query attempt always returns")
}

fn read_reply(stream: &mut UnixStream, command: &[u8], timeout: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(command)?;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let remaining = query_time_remaining(deadline)?;
        stream.set_read_timeout(Some(remaining))?;
        let count = stream
            .read(&mut chunk)
            .context("Hyprland IPC reply unavailable")?;
        if count == 0 {
            break;
        }
        if reply.len() + count > MAX_REPLY_BYTES {
            bail!("Hyprland IPC reply exceeds size limit");
        }
        reply.extend_from_slice(&chunk[..count]);
    }
    Ok(reply)
}

fn windows_from_clients(clients: Vec<Client>, active: &HashSet<i64>) -> Result<Vec<Window>> {
    let mut seen = HashSet::new();
    let mut windows = Vec::new();
    for c in clients.into_iter().filter(|c| c.mapped) {
        let address = u64::from_str_radix(c.address.strip_prefix("0x").unwrap_or(&c.address), 16)?;
        if address == 0 || !seen.insert(address) {
            bail!("invalid or duplicate Hyprland window identity");
        }
        let (Ok(pid), Ok(width), Ok(height)) = (
            u32::try_from(c.pid),
            u32::try_from(c.size[0]),
            u32::try_from(c.size[1]),
        ) else {
            continue;
        };
        if pid == 0 || !valid_dimensions(width, height) {
            continue;
        }
        windows.push(Window {
            address,
            pid,
            title: c.title,
            app_id: c.class,
            x: c.at[0],
            y: c.at[1],
            width,
            height,
            workspace: c.workspace.id,
            monitor: c.monitor,
            visible: !c.hidden && active.contains(&c.workspace.id),
            xwayland: c.xwayland,
            hidden: c.hidden,
            focus_order: c.focus_history,
        });
    }
    Ok(windows)
}

fn valid_dimensions(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_LOGICAL_PIXELS
}

/// Content-free logical geometry of the desktop frame (see [`DesktopFrame`])
/// plus its output scale. A single output's frame is its mode divided by its
/// scale, rounded as Hyprland rounds its logical monitor size. Desktop
/// capture, desktop action admission, and the virtual-pointer extent all use
/// this frame, matching the logical window geometry and window captures. The
/// common policy adapter uses it for display-scoped observation. Never
/// substitute a screenshot, XWayland root, or guessed primary monitor here.
pub fn screen_size() -> Result<(u32, u32, f64)> {
    screen_size_from_monitors(query("j/monitors")?)
}

fn screen_size_from_monitors(monitors: Vec<DisplayMonitor>) -> Result<(u32, u32, f64)> {
    let frame = desktop_frame_from_monitors(monitors)?;
    Ok((frame.width, frame.height, frame.scale))
}

/// The desktop frame and every monitor in the layout with its power state
/// and scale, both from one compositor snapshot so the size and the monitor
/// list always describe the same layout. Sizes and positions are
/// desktop-frame (logical) pixels; positions are `None` for monitors outside
/// the frame (standby). Mirrors are omitted: they repeat another output.
pub fn screen_report() -> Result<(DesktopFrame, serde_json::Value)> {
    screen_report_from_monitors(query("j/monitors")?)
}

fn screen_report_from_monitors(
    monitors: Vec<DisplayMonitor>,
) -> Result<(DesktopFrame, serde_json::Value)> {
    let frame = desktop_frame_from_monitors(monitors.clone())?;
    let report = monitor_report_for(&monitors, &frame);
    Ok((frame, report))
}

fn monitor_report_for(monitors: &[DisplayMonitor], frame: &DesktopFrame) -> serde_json::Value {
    serde_json::Value::Array(
        monitors
            .iter()
            .filter(|m| m.in_layout())
            .map(|m| {
                let size = m.logical_size().ok();
                let (fx, fy) = frame.from_layout(m.x, m.y);
                let in_frame = frame.outputs.iter().any(|o| o.name == m.name);
                serde_json::json!({
                    "name": m.name,
                    "width": size.map(|(width, _)| width),
                    "height": size.map(|(_, height)| height),
                    "scale": m.scale,
                    "powered": m.powered(),
                    "frame_x": in_frame.then_some(fx),
                    "frame_y": in_frame.then_some(fy),
                })
            })
            .collect(),
    )
}

/// One compositor snapshot of everything a desktop-scope action needs: the
/// desktop frame (screenshot coordinates) and the virtual-pointer layout.
/// `pointer` is `None` for compositors whose input uses layout coordinates
/// directly (such as KWin and Mutter over libei) rather than a virtual-pointer
/// extent.
#[derive(Clone, Debug)]
pub struct DesktopSnapshot {
    pub frame: DesktopFrame,
    pub pointer: Option<(i32, i32, u32, u32)>,
}

pub fn desktop_snapshot() -> Result<DesktopSnapshot> {
    desktop_snapshot_from_monitors(query("j/monitors")?)
}

fn desktop_snapshot_from_monitors(monitors: Vec<DisplayMonitor>) -> Result<DesktopSnapshot> {
    Ok(DesktopSnapshot {
        frame: desktop_frame_from_monitors(monitors.clone())?,
        pointer: pointer_space_from_monitors(monitors)?,
    })
}

/// Current desktop frame spanning every powered output.
pub fn desktop_frame() -> Result<DesktopFrame> {
    desktop_frame_from_monitors(query("j/monitors")?)
}

fn desktop_frame_from_monitors(monitors: Vec<DisplayMonitor>) -> Result<DesktopFrame> {
    let in_layout: Vec<DisplayMonitor> = monitors
        .into_iter()
        .filter(DisplayMonitor::in_layout)
        .collect();
    // An output in DPMS standby shows nothing, so the frame leaves it out
    // while another output is on. With every output in standby the display is
    // only idle (hypridle turned it off): keep the whole layout, as a single
    // output always did, so observation and the input that wakes it still work.
    let powered: Vec<DisplayMonitor> = if in_layout.iter().any(|m| m.dpms_status) {
        in_layout.into_iter().filter(|m| m.dpms_status).collect()
    } else {
        in_layout
    };
    if powered.is_empty() {
        bail!("Hyprland has no enabled output: every monitor is disabled or mirrors another");
    }
    let mut outputs = Vec::with_capacity(powered.len());
    for monitor in &powered {
        outputs.push(frame_output(monitor)?);
    }
    let (x, y, width, height) = bounding_box(&outputs)?;
    let scale = powered.iter().map(|m| m.scale).fold(f64::MIN, f64::max);
    Ok(DesktopFrame {
        x,
        y,
        width,
        height,
        scale,
        outputs,
    })
}

fn frame_output(monitor: &DisplayMonitor) -> Result<FrameOutput> {
    let (width, height) = monitor.logical_size()?;
    Ok(FrameOutput {
        name: monitor.name.clone(),
        x: monitor.x,
        y: monitor.y,
        width,
        height,
    })
}

/// Bounding box of logical output rectangles, in layout coordinates.
pub(super) fn bounding_box(outputs: &[FrameOutput]) -> Result<(i32, i32, u32, u32)> {
    let min_x = outputs
        .iter()
        .map(|o| i64::from(o.x))
        .min()
        .context("no outputs")?;
    let min_y = outputs
        .iter()
        .map(|o| i64::from(o.y))
        .min()
        .context("no outputs")?;
    let max_x = outputs
        .iter()
        .map(|o| i64::from(o.x) + i64::from(o.width))
        .max()
        .context("no outputs")?;
    let max_y = outputs
        .iter()
        .map(|o| i64::from(o.y) + i64::from(o.height))
        .max()
        .context("no outputs")?;
    let width = u32::try_from(max_x - min_x)?;
    let height = u32::try_from(max_y - min_y)?;
    if !valid_dimensions(width, height) {
        bail!("invalid display dimensions: {width}x{height}");
    }
    Ok((i32::try_from(min_x)?, i32::try_from(min_y)?, width, height))
}

/// Hyprland maps absolute virtual-pointer motion across the bounding box of
/// every enabled, unmirrored output's logical rectangle; DPMS standby does
/// not change the layout. Returns `(x, y, width, height)` of that box in
/// layout coordinates. All valid `wl_output` transforms (`0..=7`) are
/// supported; invalid output geometry fails closed.
fn pointer_layout_from_monitors(monitors: Vec<DisplayMonitor>) -> Result<(i32, i32, u32, u32)> {
    let mut outputs = Vec::new();
    for monitor in monitors.iter().filter(|m| m.in_layout()) {
        let output = frame_output(monitor).map_err(|error| {
            if monitor.dpms_status {
                error
            } else {
                anyhow::anyhow!("{error}, in standby")
            }
        })?;
        outputs.push(output);
    }
    bounding_box(&outputs)
}

/// Virtual-pointer layout across every enabled, unmirrored output (including
/// ones in standby). Every valid `wl_output` transform (`0..=7`) is supported;
/// invalid output geometry fails closed rather than falling back to a single
/// `wl_output` mode.
pub fn pointer_space() -> Result<Option<(i32, i32, u32, u32)>> {
    pointer_space_from_monitors(query("j/monitors")?)
}

fn pointer_space_from_monitors(
    monitors: Vec<DisplayMonitor>,
) -> Result<Option<(i32, i32, u32, u32)>> {
    let in_layout = monitors.iter().filter(|m| m.in_layout()).count();
    match pointer_layout_from_monitors(monitors) {
        Ok(layout) => Ok(Some(layout)),
        Err(error) if in_layout <= 1 => Err(error),
        // Keep the cause in the message itself: tools report only the outer
        // error, and the agent needs to know which output blocks the action.
        Err(error) => Err(anyhow::anyhow!(
            "{error}; the virtual pointer spans every monitor in the layout, including ones in standby, so it cannot be sized"
        )),
    }
}

/// Desktop capture for layouts the generic capture cannot represent. With a
/// single output this returns `None` and the caller keeps its capture
/// cascade, whose buffer is that output. With several outputs the generic
/// capture would copy only the first one, so each powered output is copied
/// with `grim -o` (which already applies `wl_output` transforms `0..=7`),
/// scaled to its logical size, and placed at its layout offset. Areas no
/// powered output covers stay black. The image is exactly the desktop frame.
///
/// The generic path is kept only once the layout is known to be a single
/// output: if the monitor query fails, the capture fails too, rather than
/// copying one output of what may be a multi-monitor desktop.
pub fn composite_desktop_capture() -> Option<Result<Vec<u8>>> {
    let monitors: Vec<DisplayMonitor> = match query("j/monitors") {
        Ok(monitors) => monitors,
        Err(error) => return Some(Err(error)),
    };
    // One output: use the generic capture cascade, whose buffer is that output.
    if monitors.len() <= 1 {
        return None;
    }
    Some(desktop_frame_from_monitors(monitors).and_then(|frame| compose_desktop_capture(&frame)))
}

/// The desktop frame and whether capturing it needs per-output composition
/// (more than one monitor in the layout), read from one compositor snapshot.
pub struct DesktopCapturePlan {
    pub frame: DesktopFrame,
    pub composite: bool,
}

pub fn desktop_capture_plan() -> Result<DesktopCapturePlan> {
    desktop_capture_plan_from_monitors(query("j/monitors")?)
}

fn desktop_capture_plan_from_monitors(monitors: Vec<DisplayMonitor>) -> Result<DesktopCapturePlan> {
    let composite = monitors.len() > 1;
    Ok(DesktopCapturePlan {
        frame: desktop_frame_from_monitors(monitors)?,
        composite,
    })
}

/// Compose `frame` from per-output captures (see [`composite_desktop_capture`]).
pub fn compose_desktop_capture(frame: &DesktopFrame) -> Result<Vec<u8>> {
    let canvas = compose_frame(frame, |output| {
        let png = capture_output_png(&output.name)?;
        Ok(image::load_from_memory_with_format(&png, image::ImageFormat::Png)?.to_rgba8())
    })?;
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(canvas).write_to(&mut encoded, image::ImageFormat::Png)?;
    Ok(encoded.into_inner())
}

fn capture_output_png(name: &str) -> Result<Vec<u8>> {
    // The PNG is decoded right away, so skip compression.
    let out = std::process::Command::new("grim")
        .args(["-t", "png", "-l", "0", "-o", name, "-"])
        .output()
        .context("grim is required for multi-monitor Hyprland desktop capture")?;
    if !out.status.success() || out.stdout.is_empty() {
        bail!(
            "grim could not capture output {name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(out.stdout)
}

/// Place each output's capture at its logical rectangle inside the frame. A
/// scaled output's capture is resized to its logical size, which must be a
/// uniform scaling of the captured image.
pub(super) fn compose_frame(
    frame: &DesktopFrame,
    mut capture: impl FnMut(&FrameOutput) -> Result<image::RgbaImage>,
) -> Result<image::RgbaImage> {
    let mut canvas = image::RgbaImage::new(frame.width, frame.height);
    for output in &frame.outputs {
        let mut image = capture(output)?;
        if (image.width(), image.height()) != (output.width, output.height) {
            let scale_x = f64::from(image.width()) / f64::from(output.width);
            let scale_y = f64::from(image.height()) / f64::from(output.height);
            if (scale_x - scale_y).abs() > 0.01 {
                bail!(
                    "output {} captured at {}x{}, which does not scale uniformly to its {}x{} \
                     logical size",
                    output.name,
                    image.width(),
                    image.height(),
                    output.width,
                    output.height
                );
            }
            image = image::imageops::resize(
                &image,
                output.width,
                output.height,
                image::imageops::FilterType::Lanczos3,
            );
        }
        let (left, top) = frame.from_layout(output.x, output.y);
        image::imageops::replace(&mut canvas, &image, i64::from(left), i64::from(top));
    }
    Ok(canvas)
}

/// wl_output transform of the single active output. Full-display screencopy
/// frames arrive in the panel's native orientation; callers use this to turn
/// them into the logical desktop frame.
pub fn single_output_transform() -> Result<u32> {
    let monitors: Vec<DisplayMonitor> = query("j/monitors")?;
    let [monitor] = monitors.as_slice() else {
        bail!("Hyprland display identity requires exactly one active output");
    };
    Ok(monitor.transform)
}

pub fn list_windows() -> Result<Vec<Window>> {
    let active = active_workspaces(query("j/monitors")?);
    windows_from_clients(query("j/clients")?, &active)
}

/// Workspaces whose windows are visible. Windows on an output in DPMS standby
/// are not visible while another output is on. With every output in standby the
/// display is only idle, so its workspaces stay on screen. An absent workspace
/// id (see [`Workspace::id`]) reads as 0 and is dropped here.
fn active_workspaces(monitors: Vec<Monitor>) -> HashSet<i64> {
    let any_powered = monitors.iter().any(|m| m.dpms_status);
    monitors
        .into_iter()
        .filter(|m| m.dpms_status || !any_powered)
        .flat_map(|m| [m.active_workspace.id, m.special_workspace.id])
        .filter(|id| *id != 0)
        .collect()
}

#[derive(Deserialize)]
struct CursorPos {
    x: f64,
    y: f64,
}

/// The pointer in Hyprland's global layout coordinates.
pub fn cursor_position() -> Result<(f64, f64)> {
    let pos: CursorPos = query("j/cursorpos")?;
    Ok((pos.x, pos.y))
}

/// Map a compositor global logical cursor position into `frame`.
pub(super) fn cursor_in_frame(frame: &DesktopFrame, (x, y): (f64, f64)) -> (i32, i32) {
    frame.from_layout(x.round() as i32, y.round() as i32)
}

/// Move the pointer (`dispatch movecursor`), no button state. For the
/// presence shape probe only.
pub fn move_cursor(x: f64, y: f64) -> Result<()> {
    let deadline = crate::interaction::operation_deadline(QUERY_TIMEOUT);
    let mut ipc = attested_ipc_connection(deadline, wayland_peer_pid(deadline)?)?;
    let command = format!(
        "dispatch movecursor {} {}",
        x.round() as i64,
        y.round() as i64
    );
    let reply = read_reply(&mut ipc, command.as_bytes(), action_capped(QUERY_TIMEOUT)?)?;
    if reply.trim_ascii() != b"ok" {
        bail!(
            "Hyprland movecursor refused: {}",
            String::from_utf8_lossy(&reply)
        );
    }
    Ok(())
}

/// Whether any output is in DPMS standby. The plugin refuses all isolated
/// and foreground input then (`session_unavailable`), by design.
pub fn any_output_asleep() -> Result<bool> {
    let monitors: Vec<Monitor> = query("j/monitors")?;
    Ok(monitors.iter().any(|monitor| !monitor.dpms_status))
}

#[derive(Deserialize)]
struct Locked {
    locked: bool,
}

/// Whether the compositor holds a session lock (`hyprctl locked`). Hyprland
/// refuses keyboard focus to windows while locked, whether or not a lock
/// client is still running.
pub fn session_locked() -> Result<bool> {
    Ok(query::<Locked>("j/locked")?.locked)
}

/// The availability predicate a compositor projection can establish, for a
/// plugin that does not name its own: a lock first, then standby.
pub fn projected_unavailable() -> Option<&'static str> {
    if session_locked().ok()? {
        return Some("session_locked");
    }
    any_output_asleep().ok()?.then_some("compositor_dpms_off")
}

pub fn window_for_address(address: u64) -> Option<Window> {
    list_windows()
        .ok()?
        .into_iter()
        .find(|w| w.address == address)
}

/// The window and its rect in the space Chromium's `Browser.getWindowBounds`
/// reports on Hyprland: offset from its output's layout origin, in that
/// output's device pixels. The rect is `None` when the window's output is not
/// in the layout, so its geometry cannot be put in that space.
pub fn browser_window(address: u64) -> Option<(Window, Option<[f64; 4]>)> {
    let window = window_for_address(address)?;
    let monitors: Vec<DisplayMonitor> = query("j/monitors").unwrap_or_default();
    let bounds = output_device_rect(&window, &monitors);
    Some((window, bounds))
}

/// Chromium on Hyprland reports window bounds relative to the window's own
/// output and multiplied by its scale, while the compositor reports global
/// logical layout coordinates (#4944).
fn output_device_rect(window: &Window, monitors: &[DisplayMonitor]) -> Option<[f64; 4]> {
    let monitor = monitors
        .iter()
        .filter(|m| m.in_layout())
        .find(|m| m.id.is_some() && m.id == window.monitor)?;
    let scale = monitor.scale;
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    Some([
        (f64::from(window.x) - f64::from(monitor.x)) * scale,
        (f64::from(window.y) - f64::from(monitor.y)) * scale,
        f64::from(window.width) * scale,
        f64::from(window.height) * scale,
    ])
}

/// AT-SPI has no native Hyprland handle. Correlate only when the title is
/// unique among this PID's mapped compositor clients, as well as AX roots.
pub fn accessibility_window(address: u64, pid: u32) -> Option<Window> {
    accessibility_target(&list_windows().ok()?, address, pid)
}

fn accessibility_target(windows: &[Window], address: u64, pid: u32) -> Option<Window> {
    let target = windows
        .iter()
        .find(|w| w.address == address && w.pid == pid)?;
    (!target.title.is_empty()
        && windows
            .iter()
            .filter(|w| w.pid == pid && w.title == target.title)
            .count()
            == 1)
        .then(|| target.clone())
}

/// True only when the compositor positively identifies the exact
/// `(address, pid)` client as native Wayland. A zero address, missing or
/// mismatched window, or an absent/XWayland flag all refuse.
pub fn native_client_attested(address: u64, pid: u32) -> bool {
    list_windows().is_ok_and(|windows| native_attestation(&windows, address, pid))
}

fn native_attestation(windows: &[Window], address: u64, pid: u32) -> bool {
    address != 0
        && windows
            .iter()
            .find(|w| w.address == address)
            .is_some_and(|w| w.pid == pid && w.xwayland == Some(false))
}

/// The pid's visible window it focused most recently. Hyprland reports no
/// stacking order, so focus history is the only attested "in use" signal.
pub fn window_in_use(pid: u32) -> Option<u64> {
    pick_window_in_use(&list_windows().ok()?, pid)
}

fn pick_window_in_use(windows: &[Window], pid: u32) -> Option<u64> {
    windows
        .iter()
        // -1: never focused, so no evidence it is the one in use.
        .filter(|w| w.pid == pid && w.visible && w.focus_order >= 0)
        .min_by_key(|w| w.focus_order)
        .map(|w| w.address)
}

/// The legacy PID-only bounds caller has no window identity: allow only a
/// single mapped client. Explicit IDs never fall back to this function.
pub fn window_for_pid(pid: u32) -> Option<Window> {
    let mut owned = list_windows().ok()?.into_iter().filter(|w| w.pid == pid);
    let first = owned.next()?;
    owned.next().is_none().then_some(first)
}

pub fn target_is_active(address: u64, pid: Option<u32>) -> Result<bool> {
    let target = window_for_address(address).context("Hyprland target no longer exists")?;
    if pid.is_some_and(|pid| pid != target.pid) {
        bail!("Hyprland target belongs to a different process");
    }
    let active: serde_json::Value = query("j/activewindow")?;
    let observed = active
        .get("address")
        .and_then(|v| v.as_str())
        .zip(active.get("pid").and_then(|v| v.as_u64()));
    Ok(crate::interaction::policy::focused(
        &(format!("0x{address:x}").as_str(), u64::from(target.pid)),
        &crate::interaction::facts::Fact::Known(observed),
    ))
}

/// Pid of the currently focused client window, or `Ok(None)` when no client
/// window holds keyboard focus.
pub fn active_window_pid() -> Result<Option<u32>> {
    let active: serde_json::Value = query("j/activewindow")?;
    if active
        .get("address")
        .and_then(|v| v.as_str())
        .is_none_or(str::is_empty)
    {
        return Ok(None);
    }
    Ok(active
        .get("pid")
        .and_then(|v| v.as_u64())
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|&pid| pid != 0))
}

fn capture_target(windows: &[Window], address: u64, pid: Option<u32>) -> Result<Window> {
    let target = windows
        .iter()
        .find(|w| w.address == address)
        .context("requested Hyprland window no longer exists; refresh list_windows")?;
    if pid.is_some_and(|pid| target.pid != pid) || target.hidden {
        bail!("requested Hyprland target ownership/visibility is unproven");
    }
    // The v1 wire request takes only the low word. Refuse collisions across
    // ALL mapped clients, including other processes and hidden windows.
    if windows
        .iter()
        .filter(|w| w.address as u32 == address as u32)
        .count()
        != 1
    {
        bail!("Hyprland toplevel export handle is ambiguous");
    }
    Ok(target.clone())
}

pub fn capture(address: u64, pid: Option<u32>) -> Result<Vec<u8>> {
    let before = capture_target(&list_windows()?, address, pid)?;
    let bytes = super::hyprland_capture::capture_toplevel_png(address)?;
    let after = capture_target(&list_windows()?, address, pid)?;
    if before != after {
        bail!("Hyprland target changed during capture; refresh the snapshot");
    }
    // Keep the established window-local logical coordinate contract. Physical
    // toplevel buffers can use a fractional render scale; do not make callers
    // infer it from a monitor mode or apply an output-origin offset.
    let image = image::load_from_memory(&bytes)?;
    if image.width() == before.width && image.height() == before.height {
        return Ok(bytes);
    }
    let image = image.resize_exact(
        before.width,
        before.height,
        image::imageops::FilterType::Triangle,
    );
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::{UnixDatagram, UnixListener};
    use std::process::{Child, Command, Stdio};

    fn window(address: u64, pid: u32) -> Window {
        Window {
            address,
            pid,
            title: "Fixture".into(),
            app_id: "fixture".into(),
            x: 967,
            y: 38,
            width: 800,
            height: 600,
            workspace: 1,
            monitor: Some(0),
            visible: true,
            xwayland: Some(false),
            hidden: false,
            focus_order: 0,
        }
    }

    fn monitor_with_id(id: i64, (x, y): (i32, i32), scale: f64) -> DisplayMonitor {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": format!("OUT-{id}"),
            "width": 1920, "height": 1200, "scale": scale,
            "x": x, "y": y, "transform": 0,
        }))
        .unwrap()
    }

    /// The #4944 sample: a 1920x1200 output at scale 1.2 placed at (0, 360)
    /// in the layout. Hyprland reported the client at (839, 398) 749x950;
    /// Chromium's `Browser.getWindowBounds` reported (1006, 45) 899x1140.
    #[test]
    fn browser_rect_is_output_local_device_pixels() {
        let browser = Window {
            x: 839,
            y: 398,
            width: 749,
            height: 950,
            monitor: Some(1),
            ..window(0x10, 42)
        };
        let monitors = [
            monitor_with_id(0, (-1920, 0), 1.0),
            monitor_with_id(1, (0, 360), 1.2),
        ];
        let rect = output_device_rect(&browser, &monitors).unwrap();
        let cdp = [1006.0, 45.0, 899.0, 1140.0];
        for (edge, (native, cdp)) in rect.iter().zip(cdp).enumerate() {
            assert!(
                (native - cdp).abs() <= 1.0,
                "edge {edge}: {rect:?} vs {cdp}"
            );
        }
    }

    #[test]
    fn browser_rect_needs_the_window_s_output_in_the_layout() {
        let unplaced = Window {
            monitor: None,
            ..window(0x10, 42)
        };
        let monitors = [monitor_with_id(0, (0, 0), 1.0)];
        assert_eq!(output_device_rect(&unplaced, &monitors), None);
        let elsewhere = Window {
            monitor: Some(2),
            ..window(0x10, 42)
        };
        assert_eq!(output_device_rect(&elsewhere, &monitors), None);
        let mut mirror = monitor_with_id(2, (0, 0), 1.0);
        mirror.mirror_of = "OUT-0".into();
        assert_eq!(output_device_rect(&elsewhere, &[mirror]), None);
        let unnamed = serde_json::from_value::<DisplayMonitor>(serde_json::json!({
            "width": 1920, "height": 1080, "scale": 1.0, "x": 0, "y": 0, "transform": 0,
        }))
        .unwrap();
        assert_eq!(output_device_rect(&unplaced, &[unnamed]), None);
    }

    #[test]
    fn window_in_use_is_the_pid_s_most_recently_focused_visible_window() {
        let ranked = |address, pid, focus_order, visible| Window {
            focus_order,
            visible,
            ..window(address, pid)
        };
        let windows = [
            ranked(0x10, 42, 3, true),
            ranked(0x20, 42, 1, true),
            ranked(0x30, 42, 0, false),
            ranked(0x40, 43, 0, true),
            ranked(0x50, 42, -1, true),
        ];
        assert_eq!(pick_window_in_use(&windows, 42), Some(0x20));
        assert_eq!(pick_window_in_use(&windows[..1], 42), Some(0x10));
        assert_eq!(pick_window_in_use(&windows[4..], 42), None);
        assert_eq!(pick_window_in_use(&windows, 44), None);
    }

    #[test]
    fn native_attestation_requires_exact_address_pid_and_native_flag() {
        let native = window(0x10, 42);
        let mut xwayland = window(0x20, 42);
        xwayland.xwayland = Some(true);
        let mut absent = window(0x30, 42);
        absent.xwayland = None;
        let windows = [native, xwayland, absent];
        assert!(native_attestation(&windows, 0x10, 42));
        assert!(!native_attestation(&windows, 0x20, 42));
        assert!(!native_attestation(&windows, 0x30, 42));
        assert!(!native_attestation(&windows, 0x10, 43));
        assert!(!native_attestation(&windows, 0x40, 42));
        assert!(!native_attestation(&windows, 0, 42));
    }

    #[test]
    fn a_client_without_focus_history_is_never_the_window_in_use() {
        let windows =
            windows_from_clients(vec![client("0x10", 42, [800, 600])], &HashSet::from([1]))
                .unwrap();
        assert_eq!(windows[0].focus_order, -1);
        assert_eq!(pick_window_in_use(&windows, 42), None);
    }

    #[test]
    fn client_xwayland_flag_is_tri_state() {
        let active = HashSet::from([1]);
        let with = |flag: Option<bool>| {
            let mut c = client("0x10", 42, [800, 600]);
            c.xwayland = flag;
            windows_from_clients(vec![c], &active)
                .unwrap()
                .remove(0)
                .xwayland
        };
        assert_eq!(with(Some(true)), Some(true));
        assert_eq!(with(Some(false)), Some(false));
        assert_eq!(with(None), None);
        // `client()` omits the field entirely: absent must deserialize to None.
        assert_eq!(client("0x10", 42, [800, 600]).xwayland, None);
    }

    #[test]
    fn exact_identity_never_falls_back_to_sibling_or_other_pid() {
        let windows = [window(0x10, 42), window(0x20, 42)];
        assert_eq!(
            capture_target(&windows, 0x10, Some(42)).unwrap().address,
            0x10
        );
        assert!(capture_target(&windows, 0x30, Some(42)).is_err());
        assert!(capture_target(&windows, 0x10, Some(43)).is_err());
    }

    #[test]
    fn accessibility_correlation_rejects_duplicate_compositor_titles() {
        let a = window(0x10, 42);
        let b = window(0x20, 42);
        assert!(accessibility_target(std::slice::from_ref(&a), a.address, a.pid).is_some());
        assert!(accessibility_target(&[a.clone(), b], a.address, a.pid).is_none());
    }

    #[test]
    fn truncated_handle_collision_refuses_even_across_pids() {
        assert!(capture_target(
            &[window(0x100000010, 42), window(0x200000010, 43)],
            0x100000010,
            Some(42)
        )
        .is_err());
    }

    #[test]
    fn off_workspace_target_is_capturable_but_hidden_target_refuses() {
        let mut target = window(0x10, 42);
        target.visible = false;
        assert!(capture_target(&[target.clone()], 0x10, Some(42)).is_ok());
        target.hidden = true;
        assert!(capture_target(&[target], 0x10, Some(42)).is_err());
    }

    #[test]
    fn stalled_ipc_reply_is_bounded() {
        let (mut client, _server) = UnixStream::pair().unwrap();
        let start = Instant::now();
        assert!(read_reply(&mut client, b"j/clients", Duration::from_millis(30)).is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    fn replying_ipc(bytes: Vec<u8>, delay: Duration) -> UnixStream {
        let (client, mut server) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut request = [0; 128];
            assert!(server.read(&mut request).unwrap() > 0);
            std::thread::sleep(delay);
            // An oversized reply may be rejected before the writer finishes.
            let _ = server.write_all(&bytes);
        });
        client
    }

    #[test]
    fn timed_out_observation_uses_fresh_connection_and_discards_partial_bytes() {
        let mut attempts = 0;
        let mut stalled = Vec::new();
        let value: serde_json::Value = query_with(
            "j/clients",
            Duration::from_millis(30),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_| {
                attempts += 1;
                if attempts == 1 {
                    let (client, mut server) = UnixStream::pair()?;
                    server.write_all(b"{\"stale\":")?;
                    stalled.push(server);
                    Ok(client)
                } else {
                    Ok(replying_ipc(b"[]".to_vec(), Duration::ZERO))
                }
            },
        )
        .unwrap();
        assert_eq!(value, serde_json::json!([]));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn healthy_slow_observation_is_not_retried() {
        let mut attempts = 0;
        let value: serde_json::Value = query_with(
            "j/monitors",
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_millis(1),
            |_| {
                attempts += 1;
                Ok(replying_ipc(b"[]".to_vec(), Duration::from_millis(30)))
            },
        )
        .unwrap();
        assert_eq!(value, serde_json::json!([]));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn observation_connection_and_attestation_errors_are_not_retried() {
        for timeout in [false, true] {
            let mut attempts = 0;
            let error = query_with::<serde_json::Value>(
                "j/clients",
                QUERY_TIMEOUT,
                QUERY_TOTAL_TIMEOUT,
                QUERY_RETRY_BACKOFF,
                |_| {
                    attempts += 1;
                    if timeout {
                        return Err(io::Error::from(io::ErrorKind::TimedOut).into());
                    }
                    bail!("could not verify same-user compositor peer");
                },
            )
            .unwrap_err();
            assert_eq!(attempts, 1);
            assert!(timeout || error.to_string().contains("same-user compositor peer"));
        }
    }

    #[test]
    fn observation_retry_must_pass_fresh_attestation() {
        let mut attempts = 0;
        let mut stalled = Vec::new();
        let error = query_with::<serde_json::Value>(
            "j/activewindow",
            Duration::from_millis(30),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_| {
                attempts += 1;
                if attempts == 2 {
                    bail!("Hyprland compositor changed during observation retry");
                }
                let (client, server) = UnixStream::pair()?;
                stalled.push(server);
                Ok(client)
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 2);
        assert!(error.to_string().contains("compositor changed"));
    }

    #[test]
    fn malformed_truncated_and_oversized_observations_are_not_retried() {
        for bytes in [
            b"invalid".to_vec(),
            b"{\"pid\"".to_vec(),
            vec![b' '; MAX_REPLY_BYTES + 1],
        ] {
            let mut attempts = 0;
            assert!(query_with::<serde_json::Value>(
                "j/clients",
                QUERY_TIMEOUT,
                QUERY_TOTAL_TIMEOUT,
                QUERY_RETRY_BACKOFF,
                |_| {
                    attempts += 1;
                    Ok(replying_ipc(bytes.clone(), Duration::ZERO))
                },
            )
            .is_err());
            assert_eq!(attempts, 1);
        }
    }

    #[test]
    fn observation_total_deadline_includes_connect_and_read() {
        let mut attempts = 0;
        let mut stalled = Vec::new();
        let start = Instant::now();
        let error = query_with::<serde_json::Value>(
            "j/clients",
            Duration::from_millis(80),
            Duration::from_millis(110),
            Duration::from_millis(1),
            |deadline| {
                attempts += 1;
                assert!(
                    deadline.saturating_duration_since(Instant::now()) <= Duration::from_millis(80)
                );
                std::thread::sleep(Duration::from_millis(10));
                let (client, server) = UnixStream::pair()?;
                stalled.push(server);
                Ok(client)
            },
        )
        .unwrap_err();
        assert!(is_query_timeout(&error));
        assert!(attempts <= QUERY_MAX_ATTEMPTS);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn observation_attempt_cap_applies_with_a_generous_total_budget() {
        let mut attempts = 0;
        let mut stalled = Vec::new();
        let error = query_with::<serde_json::Value>(
            "j/clients",
            Duration::from_millis(30),
            Duration::from_secs(10),
            Duration::from_millis(1),
            |_| {
                attempts += 1;
                let (client, server) = UnixStream::pair()?;
                stalled.push(server);
                Ok(client)
            },
        )
        .unwrap_err();
        assert!(is_query_timeout(&error));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn observation_never_writes_after_connect_consumes_total_deadline() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let mut client = Some(client);
        let mut attempts = 0;
        let error = query_with::<serde_json::Value>(
            "j/clients",
            Duration::from_millis(10),
            Duration::from_millis(10),
            Duration::from_millis(1),
            |_| {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(30));
                Ok(client.take().unwrap())
            },
        )
        .unwrap_err();
        assert!(is_query_timeout(&error));
        assert_eq!(attempts, 1);
        // The client was dropped without sending a request: EOF, not bytes.
        assert_eq!(server.read(&mut [0; 64]).unwrap(), 0);
    }

    #[test]
    fn input_and_unknown_json_commands_are_never_retried() {
        for command in ["dispatch nop", "j/dispatch nop", "j/unknown"] {
            let mut attempts = 0;
            let mut stalled = Vec::new();
            assert!(query_with::<serde_json::Value>(
                command,
                Duration::from_millis(30),
                Duration::from_secs(1),
                Duration::from_millis(1),
                |_| {
                    attempts += 1;
                    let (client, server) = UnixStream::pair()?;
                    stalled.push(server);
                    Ok(client)
                },
            )
            .is_err());
            assert_eq!(attempts, 1);
        }
    }

    #[test]
    fn observation_timeout_classifier_is_closed() {
        for (kind, expected) in [
            (io::ErrorKind::WouldBlock, true),
            (io::ErrorKind::TimedOut, true),
            (io::ErrorKind::ConnectionRefused, false),
            (io::ErrorKind::ConnectionReset, false),
            (io::ErrorKind::Interrupted, false),
            (io::ErrorKind::UnexpectedEof, false),
            (io::ErrorKind::PermissionDenied, false),
            (io::ErrorKind::InvalidData, false),
        ] {
            let error = anyhow::Error::from(io::Error::from(kind)).context("query");
            assert_eq!(is_query_timeout(&error), expected);
        }
        assert!(!is_query_timeout(&anyhow::anyhow!("identity unproven")));
        assert!(is_query_timeout(
            &query_time_remaining(Instant::now()).unwrap_err()
        ));
    }

    #[test]
    fn logical_resize_is_bounded_before_allocation() {
        assert!(valid_dimensions(3840, 2160));
        assert!(!valid_dimensions(0, 1));
        assert!(!valid_dimensions(u32::MAX, u32::MAX));
    }

    fn client(address: &str, pid: i64, size: [i32; 2]) -> Client {
        serde_json::from_value(serde_json::json!({
            "address": address,
            "mapped": true,
            "hidden": false,
            "pid": pid,
            "title": "Fixture",
            "class": "fixture",
            "at": [0, 0],
            "size": size,
            "workspace": {"id": 1},
        }))
        .unwrap()
    }

    #[test]
    fn unrepresentable_client_does_not_hide_valid_siblings() {
        let active = HashSet::from([1]);
        let windows = windows_from_clients(
            vec![
                client("0x10", 42, [800, 600]),
                client("0x20", 43, [6, -3]),
                client("0x30", -1, [800, 600]),
                client("0x40", 44, [0, 600]),
                client("0x50", 0, [800, 600]),
                client("0x60", 45, [i32::MAX, i32::MAX]),
                client("0x70", 46, [640, 480]),
            ],
            &active,
        )
        .unwrap();

        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].address, 0x10);
        assert_eq!(windows[1].address, 0x70);
    }

    #[test]
    fn null_and_duplicate_client_addresses_still_fail() {
        let active = HashSet::from([1]);
        let null_address =
            windows_from_clients(vec![client("0x0", 42, [800, 600])], &active).unwrap_err();
        assert_eq!(
            null_address.to_string(),
            "invalid or duplicate Hyprland window identity"
        );

        let duplicate_address = windows_from_clients(
            vec![
                client("0x10", 42, [800, 600]),
                client("0x10", 43, [800, 600]),
            ],
            &active,
        )
        .unwrap_err();
        assert_eq!(
            duplicate_address.to_string(),
            "invalid or duplicate Hyprland window identity"
        );

        let duplicate_unrepresentable = windows_from_clients(
            vec![client("0x10", 42, [800, 600]), client("0x10", 43, [6, -3])],
            &active,
        )
        .unwrap_err();
        assert_eq!(
            duplicate_unrepresentable.to_string(),
            "invalid or duplicate Hyprland window identity"
        );

        let unrepresentable_duplicate = windows_from_clients(
            vec![client("0x20", 43, [6, -3]), client("0x20", 44, [800, 600])],
            &active,
        )
        .unwrap_err();
        assert_eq!(
            unrepresentable_duplicate.to_string(),
            "invalid or duplicate Hyprland window identity"
        );
    }

    fn display_monitor() -> DisplayMonitor {
        serde_json::from_value(serde_json::json!({
            "width": 1920, "height": 1080, "scale": 1.0,
            "x": 0, "y": 0, "transform": 0,
        }))
        .unwrap()
    }

    fn scaled_monitor(width: u32, height: u32, scale: f64) -> DisplayMonitor {
        let mut monitor = display_monitor();
        (monitor.width, monitor.height, monitor.scale) = (width, height, scale);
        monitor
    }

    // (output mode, scale, logical frame). 1.6666666 is the #4219 laptop.
    type Size = (u32, u32);
    const SCALED_OUTPUTS: [(Size, f64, Size); 5] = [
        ((1920, 1080), 1.0, (1920, 1080)),
        ((2560, 1600), 1.25, (2048, 1280)),
        ((2880, 1800), 1.5, (1920, 1200)),
        ((2160, 1350), 1.6666666, (1296, 810)),
        ((3840, 2160), 2.0, (1920, 1080)),
    ];

    #[test]
    fn display_identity_publishes_the_logical_frame_and_scale() {
        for ((width, height), scale, logical) in SCALED_OUTPUTS {
            assert_eq!(
                screen_size_from_monitors(vec![scaled_monitor(width, height, scale)]).unwrap(),
                (logical.0, logical.1, scale),
                "{width}x{height} @ {scale}"
            );
        }
    }

    /// Hyprland maps `motion_absolute(x, y, x_extent, y_extent)` onto its
    /// logical layout as `x / x_extent`. A desktop screenshot pixel must put
    /// the pointer on the physical pixel the agent saw in the native capture.
    #[test]
    fn scaled_desktop_frame_and_virtual_pointer_extent_agree() {
        for ((mode_w, mode_h), scale, _) in SCALED_OUTPUTS {
            let (frame_w, frame_h, _) =
                screen_size_from_monitors(vec![scaled_monitor(mode_w, mode_h, scale)]).unwrap();
            let layout =
                pointer_layout_from_monitors(vec![scaled_monitor(mode_w, mode_h, scale)]).unwrap();
            let (origin_x, origin_y, extent_w, extent_h) =
                super::super::select_virtual_pointer_space((mode_w, mode_h), Some(layout));
            let extent = (extent_w, extent_h);
            assert_eq!((origin_x, origin_y), (0, 0), "{mode_w}x{mode_h} @ {scale}");
            assert_eq!(extent, (frame_w, frame_h), "{mode_w}x{mode_h} @ {scale}");

            let landed = |(x, y): (u32, u32), (extent_w, extent_h): (u32, u32)| {
                (
                    f64::from(x) / f64::from(extent_w) * f64::from(frame_w) * scale,
                    f64::from(y) / f64::from(extent_h) * f64::from(frame_h) * scale,
                )
            };
            for point in [
                (0, 0),
                (frame_w / 3, frame_h / 5),
                (frame_w / 2, frame_h / 2),
                (frame_w - 1, frame_h - 1),
            ] {
                // Desktop capture resizes the native buffer to the frame.
                let seen = (
                    f64::from(point.0) * f64::from(mode_w) / f64::from(frame_w),
                    f64::from(point.1) * f64::from(mode_h) / f64::from(frame_h),
                );
                let (x, y) = landed(point, extent);
                assert!(
                    (x - seen.0).abs() < 0.5 && (y - seen.1).abs() < 0.5,
                    "{mode_w}x{mode_h} @ {scale}: {point:?} landed at ({x}, {y}), saw {seen:?}"
                );
            }

            // The physical wl_output mode is the wrong extent on scaled
            // outputs: the pointer lands at 1 / scale of the target.
            if scale != 1.0 {
                let center = (frame_w / 2, frame_h / 2);
                let seen_x = f64::from(center.0) * f64::from(mode_w) / f64::from(frame_w);
                let (x, _) = landed(center, (mode_w, mode_h));
                assert!((x - seen_x / scale).abs() < 1.0 && (x - seen_x).abs() > 1.0);
            }
        }
    }

    fn monitor_at(name: &str, x: i32, y: i32) -> DisplayMonitor {
        let mut monitor = display_monitor();
        (monitor.name, monitor.x, monitor.y) = (name.to_string(), x, y);
        monitor
    }

    #[test]
    fn desktop_frame_spans_every_powered_output() {
        let frame =
            desktop_frame_from_monitors(vec![monitor_at("A", -1920, 0), monitor_at("B", 0, 0)])
                .unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (-1920, 0, 3840, 1080)
        );
        assert_eq!(frame.to_layout(1920, 10), (0, 10));
        assert_eq!(frame.from_layout(-1920, 0), (0, 0));
        assert_eq!(
            screen_size_from_monitors(vec![monitor_at("A", 0, 0), monitor_at("B", 1920, 0)])
                .unwrap(),
            (3840, 1080, 1.0)
        );
    }

    #[test]
    fn desktop_frame_ignores_outputs_in_standby_or_disabled() {
        let mut off = monitor_at("A", -1920, 0);
        off.dpms_status = false;
        let frame = desktop_frame_from_monitors(vec![off.clone(), monitor_at("B", 0, 0)]).unwrap();
        assert_eq!((frame.x, frame.width, frame.outputs.len()), (0, 1920, 1));
        // Only the left monitor on: the frame follows it to its layout offset.
        let mut right_off = monitor_at("B", 0, 0);
        right_off.disabled = true;
        let frame =
            desktop_frame_from_monitors(vec![monitor_at("A", -1920, 0), right_off]).unwrap();
        assert_eq!((frame.x, frame.width), (-1920, 1920));
        // Every output in standby: the display is idle, and the frame keeps it.
        let frame = desktop_frame_from_monitors(vec![off]).unwrap();
        assert_eq!(
            (frame.x, frame.width, frame.outputs.len()),
            (-1920, 1920, 1)
        );
        let mut disabled = monitor_at("A", 0, 0);
        disabled.disabled = true;
        assert!(desktop_frame_from_monitors(vec![disabled]).is_err());
    }

    /// #4161: a laptop panel with a second monitor stacked above it, so the
    /// top output sits at a negative layout offset.
    fn stacked_outputs() -> Vec<DisplayMonitor> {
        vec![monitor_at("eDP-1", 0, 0), monitor_at("HDMI-A-1", 0, -1080)]
    }

    #[test]
    fn desktop_frame_spans_outputs_stacked_at_a_negative_offset() {
        let frame = desktop_frame_from_monitors(stacked_outputs()).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height, frame.scale),
            (0, -1080, 1920, 2160, 1.0)
        );
        assert_eq!(frame.from_layout(0, -1080), (0, 0));
        assert_eq!(frame.from_layout(0, 0), (0, 1080));
        assert_eq!(frame.to_layout(960, 540), (960, -540));
        assert_eq!(
            pointer_layout_from_monitors(stacked_outputs()).unwrap(),
            (0, -1080, 1920, 2160)
        );
    }

    #[test]
    fn desktop_frame_mixes_output_scales_in_logical_pixels() {
        let mut laptop = scaled_monitor(2160, 1350, 1.6666666);
        laptop.name = "eDP-1".into();
        let mut external = monitor_at("DP-1", 1296, 0);
        (external.width, external.height) = (2560, 1440);
        let frame = desktop_frame_from_monitors(vec![laptop.clone(), external.clone()]).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (0, 0, 3856, 1440)
        );
        assert_eq!(frame.scale, 1.6666666);
        assert_eq!(
            frame
                .outputs
                .iter()
                .map(|o| (o.name.as_str(), o.x, o.width, o.height))
                .collect::<Vec<_>>(),
            [("eDP-1", 0, 1296, 810), ("DP-1", 1296, 2560, 1440)]
        );
        assert_eq!(
            pointer_layout_from_monitors(vec![laptop, external]).unwrap(),
            (0, 0, 3856, 1440)
        );
    }

    #[test]
    fn mirrored_outputs_have_no_area_in_the_frame_or_pointer_layout() {
        let mut mirror = monitor_at("HDMI-A-1", 1920, 0);
        mirror.mirror_of = "eDP-1".into();
        let monitors = vec![monitor_at("eDP-1", 0, 0), mirror];
        let frame = desktop_frame_from_monitors(monitors.clone()).unwrap();
        assert_eq!(
            (frame.width, frame.height, frame.outputs.len()),
            (1920, 1080, 1)
        );
        assert_eq!(
            pointer_layout_from_monitors(monitors).unwrap(),
            (0, 0, 1920, 1080)
        );
    }

    #[test]
    fn screen_report_describes_the_same_snapshot_as_its_frame() {
        let mut off = monitor_at("C", 1920, 0);
        off.dpms_status = false;
        let (frame, report) = screen_report_from_monitors(vec![
            monitor_at("A", -1920, 0),
            monitor_at("B", 0, 0),
            off,
        ])
        .unwrap();
        assert_eq!((frame.x, frame.width, frame.height), (-1920, 3840, 1080));
        let report = report.as_array().unwrap();
        assert_eq!(report.len(), 3);
        assert_eq!(
            (report[0]["frame_x"].as_i64(), report[1]["frame_x"].as_i64()),
            (Some(0), Some(1920))
        );
        assert_eq!(
            (
                report[2]["powered"].as_bool(),
                report[2]["frame_x"].as_i64()
            ),
            (Some(false), None)
        );
        assert!(screen_report_from_monitors(vec![]).is_err());
    }

    #[test]
    fn window_geometry_is_rebased_onto_the_frame_origin() {
        let frame =
            desktop_frame_from_monitors(vec![monitor_at("A", -1920, 0), monitor_at("B", 0, 0)])
                .unwrap();
        let mut windows = vec![crate::x11::WindowInfo {
            xid: 1,
            pid: Some(42),
            app_name: "fixture".into(),
            title: "Fixture".into(),
            is_on_screen: true,
            z_index: None,
            x: -1820,
            y: 36,
            width: 800,
            height: 600,
        }];
        frame.rebase_windows(&mut windows);
        assert_eq!((windows[0].x, windows[0].y), (100, 36));

        // A window whose geometry the compositor did not report stays unknown.
        windows[0].x = 0;
        windows[0].y = 0;
        windows[0].width = 0;
        windows[0].height = 0;
        frame.rebase_windows(&mut windows);
        assert_eq!((windows[0].x, windows[0].y), (0, 0));
    }

    #[test]
    fn capture_plan_composes_every_layout_with_more_than_one_monitor() {
        let plan = desktop_capture_plan_from_monitors(vec![monitor_at("A", 0, 0)]).unwrap();
        assert!(!plan.composite);
        // A second monitor, even in standby, means the generic capture (which
        // copies one output) cannot be trusted to be the frame.
        let mut standby = monitor_at("B", 1920, 0);
        standby.dpms_status = false;
        let plan =
            desktop_capture_plan_from_monitors(vec![monitor_at("A", 0, 0), standby]).unwrap();
        assert!(plan.composite);
        assert_eq!((plan.frame.width, plan.frame.outputs.len()), (1920, 1));
    }

    #[test]
    fn pointer_space_supports_valid_transforms_and_refuses_invalid_ones() {
        let mut rotated = monitor_at("B", 0, 0);
        rotated.transform = 1;
        // One rotated output: its logical rectangle (axes swapped) is the layout.
        assert_eq!(
            pointer_space_from_monitors(vec![rotated.clone()]).unwrap(),
            Some((0, 0, 1080, 1920))
        );
        // One flipped output: odd transform swaps axes too.
        let mut flipped = monitor_at("B", 0, 0);
        flipped.transform = 5;
        assert_eq!(
            pointer_space_from_monitors(vec![flipped]).unwrap(),
            Some((0, 0, 1080, 1920))
        );
        // A rotated output in standby beside a powered one stays in the pointer layout.
        rotated.dpms_status = false;
        let monitors = vec![monitor_at("A", -1920, 0), rotated];
        let frame = desktop_frame_from_monitors(monitors.clone()).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (-1920, 0, 1920, 1080)
        );
        assert_eq!(
            pointer_space_from_monitors(monitors.clone()).unwrap(),
            Some((-1920, 0, 3000, 1920))
        );
        assert!(desktop_snapshot_from_monitors(monitors).is_ok());

        // An invalid transform in standby beside a powered one fails closed, naming the output.
        let mut invalid = monitor_at("B", 0, 0);
        invalid.transform = 8;
        invalid.dpms_status = false;
        let monitors = vec![monitor_at("A", -1920, 0), invalid.clone()];
        assert!(desktop_frame_from_monitors(monitors.clone()).is_ok());
        let error = pointer_space_from_monitors(monitors.clone())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("B") && error.contains("8") && error.contains("in standby"),
            "{error}"
        );
        assert!(desktop_snapshot_from_monitors(monitors).is_err());

        // An invalid transform on a lone output also fails closed, naming the output.
        invalid.dpms_status = true;
        let error = pointer_space_from_monitors(vec![invalid])
            .unwrap_err()
            .to_string();
        assert!(error.contains("B") && error.contains("8"), "{error}");

        // An unrotated pair stays as is.
        assert_eq!(
            pointer_space_from_monitors(vec![monitor_at("A", -1920, 0), monitor_at("B", 0, 0)])
                .unwrap(),
            Some((-1920, 0, 3840, 1080))
        );
    }

    #[test]
    fn frame_points_off_every_output_are_detected() {
        // L-shaped layout: a gap at the bottom right of the bounding box.
        let frame =
            desktop_frame_from_monitors(vec![monitor_at("A", 0, 0), monitor_at("B", 1920, -1080)])
                .unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (0, -1080, 3840, 2160)
        );
        assert!(frame.output_contains_layout(10, 10));
        assert!(frame.output_contains_layout(1920, -1080));
        assert!(frame.output_contains_layout(3839, -1));
        assert!(!frame.output_contains_layout(1920, 0));
        assert!(!frame.output_contains_layout(10, -10));
        assert!(!frame.output_contains_layout(3840, -1));
    }

    #[test]
    fn desktop_frame_supports_all_transforms_on_single_and_multi_output() {
        for transform in 0..=7 {
            let expected = if transform % 2 == 1 {
                (1080, 1920)
            } else {
                (1920, 1080)
            };
            let mut left = monitor_at("DP-1", 0, 0);
            left.transform = transform;
            let single = desktop_frame_from_monitors(vec![left.clone()]).unwrap();
            assert_eq!(
                (single.width, single.height),
                expected,
                "single transform {transform}"
            );
            let right = monitor_at("DP-2", expected.0 as i32, 0);
            let pair = desktop_frame_from_monitors(vec![left.clone(), right.clone()]).unwrap();
            assert_eq!(
                (pair.x, pair.y, pair.width, pair.height),
                (0, 0, expected.0 + 1920, expected.1.max(1080)),
                "pair transform {transform}"
            );
            assert_eq!(
                (pair.outputs[0].width, pair.outputs[0].height),
                expected,
                "left output transform {transform}"
            );
            assert_eq!(
                pointer_layout_from_monitors(vec![left, right]).unwrap(),
                (0, 0, expected.0 + 1920, expected.1.max(1080)),
                "pointer layout transform {transform}"
            );
        }
    }

    #[test]
    fn pointer_layout_keeps_outputs_in_standby() {
        let mut standby = monitor_at("HDMI-A-1", 0, -1080);
        standby.dpms_status = false;
        let monitors = vec![monitor_at("eDP-1", 0, 0), standby];
        let frame = desktop_frame_from_monitors(monitors.clone()).unwrap();
        assert_eq!((frame.y, frame.height), (0, 1080));
        assert_eq!(
            pointer_layout_from_monitors(monitors).unwrap(),
            (0, -1080, 1920, 2160)
        );
    }

    /// A desktop-frame point must land on the same layout point after the
    /// pointer maps `abs / extent` across its layout box.
    #[test]
    fn frame_points_reach_the_pointer_layout_at_a_negative_offset() {
        let frame = desktop_frame_from_monitors(stacked_outputs()).unwrap();
        let layout = pointer_layout_from_monitors(stacked_outputs()).unwrap();
        let (origin_x, origin_y, extent_w, extent_h) =
            super::super::select_virtual_pointer_space((1920, 1080), Some(layout));
        for point in [(0, 0), (10, 80), (960, 1079), (960, 1080), (1919, 2159)] {
            let (layout_x, layout_y) = frame.to_layout(point.0, point.1);
            let (abs_x, abs_y) = super::super::pointer_abs(
                origin_x, origin_y, extent_w, extent_h, layout_x, layout_y,
            );
            let landed = (
                layout.0
                    + (f64::from(abs_x) / f64::from(extent_w) * f64::from(layout.2)).round() as i32,
                layout.1
                    + (f64::from(abs_y) / f64::from(extent_h) * f64::from(layout.3)).round() as i32,
            );
            assert_eq!(landed, (layout_x, layout_y), "frame point {point:?}");
        }
    }

    #[test]
    fn display_identity_reports_the_logical_frame_of_rotated_outputs() {
        for (transform, expected) in [
            (0, (1920, 1080)),
            (1, (1080, 1920)),
            (2, (1920, 1080)),
            (3, (1080, 1920)),
            (4, (1920, 1080)),
            (5, (1080, 1920)),
            (6, (1920, 1080)),
            (7, (1080, 1920)),
        ] {
            let mut monitor = display_monitor();
            monitor.transform = transform;
            let (width, height, _) = screen_size_from_monitors(vec![monitor]).unwrap();
            assert_eq!((width, height), expected, "transform {transform}");
        }
    }

    #[test]
    fn multi_monitor_rotated_layout_with_fractional_scales_and_offsets() {
        // Left: 1920x1080 @ 1.25 rotated 90° -> logical 864x1536 at (-864, -200).
        let mut left = scaled_monitor(1920, 1080, 1.25);
        (left.name, left.x, left.y, left.transform) = ("DP-1".into(), -864, -200, 1);
        // Center: 2880x1800 @ 1.5 normal -> logical 1920x1200 at (0, 0).
        let mut center = scaled_monitor(2880, 1800, 1.5);
        (center.name, center.x, center.y, center.transform) = ("eDP-1".into(), 0, 0, 0);
        // Right: 3840x2160 @ 2.0 flipped-270° -> logical 1080x1920 at (1920, -100).
        let mut right = scaled_monitor(3840, 2160, 2.0);
        (right.name, right.x, right.y, right.transform) = ("HDMI-A-1".into(), 1920, -100, 7);

        let monitors = vec![left, center, right];
        let (frame, report) = screen_report_from_monitors(monitors.clone()).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height, frame.scale),
            (-864, -200, 3864, 2020, 2.0)
        );
        assert_eq!(
            pointer_layout_from_monitors(monitors.clone()).unwrap(),
            (-864, -200, 3864, 2020)
        );
        let report = report.as_array().unwrap();
        assert_eq!(
            (
                report[0]["width"].as_u64(),
                report[0]["height"].as_u64(),
                report[0]["frame_x"].as_i64(),
                report[0]["frame_y"].as_i64(),
            ),
            (Some(864), Some(1536), Some(0), Some(0))
        );
        assert_eq!(
            (
                report[1]["width"].as_u64(),
                report[1]["height"].as_u64(),
                report[1]["frame_x"].as_i64(),
                report[1]["frame_y"].as_i64(),
            ),
            (Some(1920), Some(1200), Some(864), Some(200))
        );
        assert_eq!(
            (
                report[2]["width"].as_u64(),
                report[2]["height"].as_u64(),
                report[2]["frame_x"].as_i64(),
                report[2]["frame_y"].as_i64(),
            ),
            (Some(1080), Some(1920), Some(2784), Some(100))
        );

        // Interior points on rotated portrait spans are included; gaps above/below are not.
        assert!(frame.output_contains_layout(-100, 1300));
        assert!(frame.output_contains_layout(960, 600));
        assert!(frame.output_contains_layout(2500, 1700));
        assert!(!frame.output_contains_layout(500, -100));
        assert!(!frame.output_contains_layout(500, 1500));
        assert!(!frame.output_contains_layout(-100, 1500));
        assert!(!frame.output_contains_layout(2500, -150));

        // Additional fractional-scale rotated combinations match Hyprland's rounding.
        for ((w, h), scale, transform, expected) in [
            ((1920, 1080), 1.5, 3, (720, 1280)),
            ((2560, 1440), 1.25, 5, (1152, 2048)),
            ((2160, 1350), 1.6666666, 1, (810, 1296)),
            ((3840, 2160), 2.0, 6, (1920, 1080)),
        ] {
            let mut m = scaled_monitor(w, h, scale);
            m.transform = transform;
            let (lw, lh, _) = screen_size_from_monitors(vec![m]).unwrap();
            assert_eq!((lw, lh), expected, "{w}x{h} @ {scale} t={transform}");
        }

        // Virtual pointer round-trips frame points on both rotated and normal monitors.
        let layout = pointer_layout_from_monitors(monitors).unwrap();
        let (origin_x, origin_y, extent_w, extent_h) =
            super::super::select_virtual_pointer_space((1920, 1080), Some(layout));
        for point in [(0, 0), (764, 1401), (1824, 800), (3324, 1900)] {
            let (layout_x, layout_y) = frame.to_layout(point.0, point.1);
            let (abs_x, abs_y) = super::super::pointer_abs(
                origin_x, origin_y, extent_w, extent_h, layout_x, layout_y,
            );
            let landed = (
                layout.0
                    + (f64::from(abs_x) / f64::from(extent_w) * f64::from(layout.2)).round() as i32,
                layout.1
                    + (f64::from(abs_y) / f64::from(extent_h) * f64::from(layout.3)).round() as i32,
            );
            assert_eq!(landed, (layout_x, layout_y), "frame point {point:?}");
        }
    }

    #[test]
    fn cursor_position_maps_across_rotated_and_unrotated_monitors() {
        // Negative-offset rotated output beside unrotated output at origin.
        let mut rotated = scaled_monitor(1920, 1080, 1.25);
        (rotated.name, rotated.x, rotated.y, rotated.transform) = ("DP-1".into(), -864, -200, 1);
        let mut normal = scaled_monitor(2880, 1800, 1.5);
        (normal.name, normal.x, normal.y, normal.transform) = ("eDP-1".into(), 0, 0, 0);
        let frame = desktop_frame_from_monitors(vec![rotated, normal]).unwrap();

        assert_eq!(cursor_in_frame(&frame, (-864.0, -200.0)), (0, 0));
        assert_eq!(cursor_in_frame(&frame, (-100.4, 1200.6)), (764, 1401));
        assert_eq!(cursor_in_frame(&frame, (-1.0, 1335.0)), (863, 1535));
        assert_eq!(cursor_in_frame(&frame, (0.0, 0.0)), (864, 200));
        assert_eq!(cursor_in_frame(&frame, (960.0, 600.0)), (1824, 800));
        assert_eq!(cursor_in_frame(&frame, (1919.0, 1199.0)), (2783, 1399));

        // Positive non-zero layout origin with rotated output first.
        let mut left = monitor_at("DP-1", 100, 50);
        left.transform = 3;
        let right = monitor_at("DP-2", 1180, 50);
        let frame = desktop_frame_from_monitors(vec![left, right]).unwrap();
        assert_eq!(cursor_in_frame(&frame, (100.0, 50.0)), (0, 0));
        assert_eq!(cursor_in_frame(&frame, (640.0, 1010.0)), (540, 960));
        assert_eq!(cursor_in_frame(&frame, (1180.0, 50.0)), (1080, 0));
        assert_eq!(cursor_in_frame(&frame, (2140.0, 590.0)), (2040, 540));

        // Issue #8731: two monitors, second rotated 90° (transform 1).
        let primary = monitor_at("DP-1", 0, 0);
        let mut portrait = monitor_at("DP-2", 1920, -420);
        portrait.transform = 1;
        let frame = desktop_frame_from_monitors(vec![primary, portrait]).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (0, -420, 3000, 1920)
        );
        assert_eq!(cursor_in_frame(&frame, (500.0, 300.0)), (500, 720));
        assert_eq!(cursor_in_frame(&frame, (2400.0, -400.0)), (2400, 20));
        assert_eq!(cursor_in_frame(&frame, (2400.0, 1400.0)), (2400, 1820));
    }

    #[test]
    fn composed_frame_places_each_output_at_its_logical_rectangle() {
        let red = image::Rgba([255, 0, 0, 255]);
        let blue = image::Rgba([0, 0, 255, 255]);
        let mut panel = monitor_at("panel", 0, 0);
        (panel.width, panel.height) = (2, 2);
        // A scale-2 output stacked above the panel: its physical 4x4 capture
        // covers a 2x2 logical rectangle and must not spill onto the panel.
        let mut above = scaled_monitor(4, 4, 2.0);
        (above.name, above.y) = ("above".into(), -2);
        let frame = desktop_frame_from_monitors(vec![panel, above]).unwrap();
        let canvas = compose_frame(&frame, |output| {
            Ok(match output.name.as_str() {
                "above" => image::RgbaImage::from_pixel(4, 4, red),
                _ => image::RgbaImage::from_pixel(2, 2, blue),
            })
        })
        .unwrap();
        assert_eq!(canvas.dimensions(), (2, 4));
        for x in 0..2 {
            assert_eq!(*canvas.get_pixel(x, 0), red);
            assert_eq!(*canvas.get_pixel(x, 1), red);
            assert_eq!(*canvas.get_pixel(x, 2), blue);
            assert_eq!(*canvas.get_pixel(x, 3), blue);
        }

        let error = compose_frame(&frame, |_| Ok(image::RgbaImage::new(4, 2))).unwrap_err();
        assert!(
            error.to_string().contains("does not scale uniformly"),
            "{error}"
        );
    }

    #[test]
    fn composed_frame_places_rotated_output_and_rejects_unswapped_capture() {
        let red = image::Rgba([255, 0, 0, 255]);
        let blue = image::Rgba([0, 0, 255, 255]);
        // 4x2 rotated 90° -> 2x4 logical at (-2, 0), beside a 4x2 normal output at (0, 0).
        let mut rotated = monitor_at("DP-1", -2, 0);
        (rotated.width, rotated.height, rotated.transform) = (4, 2, 1);
        let mut normal = monitor_at("DP-2", 0, 0);
        (normal.width, normal.height) = (4, 2);
        let frame = desktop_frame_from_monitors(vec![rotated, normal]).unwrap();
        assert_eq!((frame.x, frame.y, frame.width, frame.height), (-2, 0, 6, 4));
        let canvas = compose_frame(&frame, |output| {
            Ok(match output.name.as_str() {
                // `grim -o` already returns the rotated buffer in logical orientation.
                "DP-1" => image::RgbaImage::from_pixel(4, 8, red),
                _ => image::RgbaImage::from_pixel(4, 2, blue),
            })
        })
        .unwrap();
        assert_eq!(canvas.dimensions(), (6, 4));
        assert_eq!(*canvas.get_pixel(0, 0), red);
        assert_eq!(*canvas.get_pixel(1, 3), red);
        assert_eq!(*canvas.get_pixel(2, 0), blue);
        assert_eq!(*canvas.get_pixel(5, 1), blue);

        // An unrotated 4x2 capture for the 2x4 rotated output fails closed.
        let error = compose_frame(&frame, |_| Ok(image::RgbaImage::new(4, 2))).unwrap_err();
        assert!(
            error.to_string().contains("DP-1")
                && error.to_string().contains("does not scale uniformly"),
            "{error}"
        );
    }

    #[test]
    fn display_identity_rejects_missing_and_unsupported_frames() {
        assert!(screen_size_from_monitors(vec![]).is_err());
        for scale in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let mut monitor = display_monitor();
            monitor.scale = scale;
            assert!(screen_size_from_monitors(vec![monitor]).is_err());
        }
        for transform in [8, 9, u32::MAX] {
            let mut monitor = monitor_at("DP-2", 0, 0);
            monitor.transform = transform;
            let error = screen_size_from_monitors(vec![monitor.clone()])
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("DP-2") && error.contains(&transform.to_string()),
                "transform {transform}: {error}"
            );
            let pair_error =
                desktop_frame_from_monitors(vec![monitor_at("DP-1", -1920, 0), monitor])
                    .unwrap_err()
                    .to_string();
            assert!(
                pair_error.contains("DP-2") && pair_error.contains(&transform.to_string()),
                "pair transform {transform}: {pair_error}"
            );
        }
        let mut unnamed = display_monitor();
        unnamed.transform = 8;
        let error = desktop_frame_from_monitors(vec![unnamed])
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("<unnamed>") && error.contains("8"),
            "{error}"
        );

        // Disabled and mirrored outputs with invalid transforms are outside the layout.
        let mut disabled = monitor_at("DP-3", 1920, 0);
        disabled.transform = 99;
        disabled.disabled = true;
        let mut mirror = monitor_at("HDMI-A-1", 0, 0);
        mirror.transform = 99;
        mirror.mirror_of = "DP-1".into();
        let frame =
            desktop_frame_from_monitors(vec![monitor_at("DP-1", 0, 0), disabled, mirror]).unwrap();
        assert_eq!((frame.width, frame.height), (1920, 1080));
    }

    #[test]
    fn compose_frame_places_each_output_at_its_logical_rect() {
        let frame = DesktopFrame {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
            scale: 1.0,
            outputs: vec![
                FrameOutput {
                    name: "A".into(),
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                FrameOutput {
                    name: "B".into(),
                    x: 2,
                    y: 0,
                    width: 2,
                    height: 2,
                },
            ],
        };
        let canvas = compose_frame(&frame, |output| {
            let pixel = if output.name == "A" {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            };
            Ok(image::RgbaImage::from_pixel(
                output.width,
                output.height,
                image::Rgba(pixel),
            ))
        })
        .unwrap();
        assert_eq!(canvas.dimensions(), (4, 2));
        assert_eq!(canvas.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(canvas.get_pixel(3, 0).0, [0, 255, 0, 255]);
    }

    #[test]
    fn display_identity_rejects_empty_oversized_and_missing_geometry() {
        for (width, height) in [(0, 1080), (1920, 0), (u32::MAX, u32::MAX)] {
            let mut monitor = display_monitor();
            (monitor.width, monitor.height) = (width, height);
            assert!(screen_size_from_monitors(vec![monitor]).is_err());
        }
        let value = serde_json::json!({
            "width": 1920, "height": 1080, "scale": 1.0, "x": 0, "y": 0,
        });
        assert!(serde_json::from_value::<DisplayMonitor>(value).is_err());
    }

    // Only the fields `Monitor` reads are kept from the real `j/monitors` reply.
    // Hyprland 0.57.0 omits `id` from an unused `specialWorkspace`.
    const MONITORS_WITHOUT_SPECIAL_ID: &str = r#"[
        {
            "activeWorkspace": {"id": 1, "name": "1"},
            "specialWorkspace": {"address": "", "type": "", "name": ""},
            "dpmsStatus": true
        }
    ]"#;

    const MONITORS_WITH_SPECIAL_ID: &str = r#"[
        {
            "activeWorkspace": {"id": 1, "name": "1"},
            "specialWorkspace": {
                "id": -99, "address": "0x1", "type": "special",
                "name": "special:scratch"
            },
            "dpmsStatus": true
        }
    ]"#;

    #[test]
    fn monitor_reply_accepts_a_special_workspace_without_an_id() {
        let without_id: Vec<Monitor> = serde_json::from_str(MONITORS_WITHOUT_SPECIAL_ID).unwrap();
        assert_eq!(active_workspaces(without_id), HashSet::from([1]));

        // A reported id still decides visibility, so the tolerance above does
        // not hide windows on a special workspace.
        let with_id: Vec<Monitor> = serde_json::from_str(MONITORS_WITH_SPECIAL_ID).unwrap();
        assert_eq!(active_workspaces(with_id), HashSet::from([1, -99]));
    }

    #[test]
    fn desktop_name_matches_hyprland_tokens_only() {
        for (value, expected) in [
            (None, false),
            (Some(""), false),
            (Some("sway"), false),
            (Some("ubuntu:GNOME"), false),
            (Some("Hyprland"), true),
            (Some("hyprland"), true),
            (Some("wlroots: Hyprland "), true),
        ] {
            assert_eq!(desktop_names_hyprland(value), expected, "{value:?}");
        }
    }

    #[test]
    fn session_probe_distinguishes_attested_stale_and_unknown_peers() {
        assert_eq!(
            classify_session_probe(false, Ok(42), Some(42)),
            SessionProbe::Hyprland(42)
        );
        assert_eq!(
            classify_session_probe(true, Ok(42), Some(42)),
            SessionProbe::Hyprland(42)
        );
        // Live peer mismatch is unrelated even when XDG_CURRENT_DESKTOP was inherited.
        assert_eq!(
            classify_session_probe(false, Ok(10), Some(20)),
            SessionProbe::Unrelated
        );
        assert_eq!(
            classify_session_probe(true, Ok(10), Some(20)),
            SessionProbe::Unrelated
        );
        // Missing or dead sockets are unrelated unless the session declares Hyprland.
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::ConnectionRefused] {
            assert_eq!(
                classify_session_probe(false, Err(Some(kind)), None),
                SessionProbe::Unrelated
            );
            assert_eq!(
                classify_session_probe(true, Err(Some(kind)), None),
                SessionProbe::Unknown
            );
        }
        // Transient, permission, config, and Wayland-peer failures fail closed.
        for ipc_err in [
            Err(Some(io::ErrorKind::TimedOut)),
            Err(Some(io::ErrorKind::PermissionDenied)),
            Err(None),
        ] {
            assert_eq!(
                classify_session_probe(false, ipc_err, None),
                SessionProbe::Unknown
            );
        }
        assert_eq!(
            classify_session_probe(false, Ok(42), None),
            SessionProbe::Unknown
        );
    }

    const CASE_ENV: &str = "CUA_TEST_HYPRLAND_CASE";
    const ATTESTATION_TEST: &str =
        "wayland::hyprland::tests::hyprland_session_attestation_skips_stale_and_foreign_sockets";
    const RECOVERY_TEST: &str =
        "wayland::hyprland::tests::hyprland_recovery_selects_the_instance_serving_wayland_display";

    /// `test` run again in a child process, as `case` of the session in
    /// `runtime` and without the host's session variables.
    fn session_child(test: &str, case: &str, runtime: &Path) -> Command {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env("HOME", runtime)
            .env(CASE_ENV, case)
            .env("CUA_DRIVER_RS_ENABLE_WAYLAND", "1")
            .env("XDG_RUNTIME_DIR", runtime);
        if let Some(ld_library_path) = std::env::var_os("LD_LIBRARY_PATH") {
            child.env("LD_LIBRARY_PATH", ld_library_path);
        }
        child
    }

    fn assert_child_passed(case: &str, child: &mut Command) {
        let result = child.output().unwrap();
        assert!(result.status.success(), "case={case}: {result:?}");
        assert!(
            String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "case={case}: {result:?}"
        );
    }

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }

    /// Listen on `socket` from another process, so its peer is not the one
    /// serving the test's `WAYLAND_DISPLAY`.
    fn foreign_listener(runtime: &Path, socket: &Path) -> ChildGuard {
        let mut helper = ChildGuard(
            session_child(ATTESTATION_TEST, "foreign_listener", runtime)
                .env("CUA_TEST_HYPRLAND_SOCKET", socket)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut reader = BufReader::new(helper.0.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line).unwrap();
            assert!(read > 0, "foreign listener exited before binding socket");
            if line.trim() == "CUA_HYPRLAND_LISTENER_READY" {
                return helper;
            }
        }
    }

    #[test]
    fn hyprland_session_attestation_skips_stale_and_foreign_sockets() {
        if let Ok(case) = std::env::var(CASE_ENV) {
            match case.as_str() {
                "foreign_listener" => {
                    let socket = std::env::var_os("CUA_TEST_HYPRLAND_SOCKET").unwrap();
                    let _listener = UnixListener::bind(socket).unwrap();
                    println!("\nCUA_HYPRLAND_LISTENER_READY");
                    let _ = io::stdout().flush();
                    let mut buf = [0u8; 1];
                    let _ = io::stdin().read(&mut buf);
                }
                "stale_missing_other_desktop" => {
                    assert!(!is_session());
                }
                "stale_missing_unset_desktop_missing_wayland" => {
                    assert!(!is_session());
                    let err = crate::wayland::list_windows_checked(None).unwrap_err();
                    assert!(
                        err.to_string()
                            .contains("wlroots window enumeration unavailable"),
                        "{err:#}"
                    );
                }
                "missing_declared_hyprland" => {
                    assert!(is_session());
                    let err = crate::wayland::list_windows_checked(None).unwrap_err();
                    assert!(
                        err.to_string()
                            .contains("Hyprland window enumeration unavailable"),
                        "{err:#}"
                    );
                }
                "foreign_live_peer" => {
                    assert!(!is_session());
                }
                "attested_and_pinned" => {
                    let socket = std::env::var_os("CUA_TEST_HYPRLAND_SOCKET").unwrap();
                    assert!(is_session());
                    std::fs::remove_file(socket).unwrap();
                    // Recognition stays pinned so later socket loss fails closed.
                    assert!(is_session());
                    let err = crate::wayland::list_windows_checked(None).unwrap_err();
                    assert!(
                        err.to_string()
                            .contains("Hyprland window enumeration unavailable"),
                        "{err:#}"
                    );
                }
                other => panic!("unexpected test case: {other}"),
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path();
        let _display = UnixListener::bind(runtime.join("wayland-7")).unwrap();

        let run = |case: &str,
                   display: &str,
                   sig: &str,
                   desktop: Option<&str>,
                   socket: Option<&std::path::Path>| {
            let mut child = session_child(ATTESTATION_TEST, case, runtime);
            child
                .env("WAYLAND_DISPLAY", display)
                .env("HYPRLAND_INSTANCE_SIGNATURE", sig);
            if let Some(desktop) = desktop {
                child.env("XDG_CURRENT_DESKTOP", desktop);
            }
            if let Some(socket) = socket {
                child.env("CUA_TEST_HYPRLAND_SOCKET", socket);
            }
            assert_child_passed(case, &mut child);
        };

        run(
            "stale_missing_other_desktop",
            "wayland-7",
            "stale",
            Some("sway"),
            None,
        );
        run(
            "stale_missing_unset_desktop_missing_wayland",
            "missing-wayland",
            "stale",
            None,
            None,
        );
        run(
            "missing_declared_hyprland",
            "wayland-7",
            "stale",
            Some("Hyprland"),
            None,
        );

        let foreign_dir = runtime.join("hypr").join("foreign");
        std::fs::create_dir_all(&foreign_dir).unwrap();
        let foreign_socket = foreign_dir.join(".socket.sock");
        let helper = foreign_listener(runtime, &foreign_socket);
        run(
            "foreign_live_peer",
            "wayland-7",
            "foreign",
            Some("Hyprland"),
            None,
        );
        drop(helper);

        let live_dir = runtime.join("hypr").join("live");
        std::fs::create_dir_all(&live_dir).unwrap();
        let live_socket = live_dir.join(".socket.sock");
        let _live = UnixListener::bind(&live_socket).unwrap();
        run(
            "attested_and_pinned",
            "wayland-7",
            "live",
            None,
            Some(&live_socket),
        );
    }

    #[test]
    fn hyprland_recovery_selects_the_instance_serving_wayland_display() {
        const EXPECTED_ENV: &str = "CUA_TEST_HYPRLAND_EXPECTED";

        if let Ok(case) = std::env::var(CASE_ENV) {
            let expected = std::env::var(EXPECTED_ENV).unwrap();
            match case.as_str() {
                "recovers" => {
                    assert!(is_session());
                    let (x, _) = cursor_position().unwrap();
                    assert_eq!(x.to_string(), expected);
                    // Only the expected instance has the input plugin.
                    let input_dir = super::super::hyprland_input::input_dir().unwrap();
                    assert_eq!(input_dir, instance_dir().unwrap());
                    assert!(input_dir.join("cua-input-v3.sock").exists());
                    move_cursor(1.0, 2.0).unwrap();
                }
                "unmatched" => {
                    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
                        assert_eq!(instance_dir().unwrap(), configured_instance_dir().unwrap());
                    } else {
                        assert!(instance_dir().is_err());
                    }
                    let error = cursor_position().unwrap_err();
                    assert!(error.to_string().contains(&expected), "{error:#}");
                    assert!(
                        matches!(
                            error.downcast_ref::<io::Error>().map(io::Error::kind),
                            Some(io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
                        ),
                        "{error:#}"
                    );
                    assert!(!is_session());
                }
                "named_only" => {
                    assert_eq!(
                        crate::desktop::desktop().compositor(),
                        Some(crate::desktop::Compositor::Other)
                    );
                    assert!(!is_session());
                }
                "foreign_signature" => {
                    let error = move_cursor(1.0, 2.0).unwrap_err();
                    assert!(error.to_string().contains(&expected), "{error:#}");
                }
                other => panic!("unexpected test case: {other}"),
            }
            return;
        }

        /// Answer as the instance whose cursor is at `x`.
        fn serve(socket: &Path, x: u32) {
            let listener = UnixListener::bind(socket).unwrap();
            let plugin = UnixListener::bind(socket.with_file_name("cua-input-v3.sock")).unwrap();
            std::thread::spawn(move || {
                let _plugin = plugin;
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut request = [0u8; 64];
                    // Peer-attestation probes connect without sending a command.
                    let count = stream.read(&mut request).unwrap_or(0);
                    let _ = match &request[..count] {
                        b"j/cursorpos" => {
                            stream.write_all(format!(r#"{{"x":{x},"y":0}}"#).as_bytes())
                        }
                        b"dispatch movecursor 1 2" => stream.write_all(b"ok"),
                        _ => Ok(()),
                    };
                }
            });
        }

        // The instance directories exist, in this order, before any socket.
        // Swapping their roles then swaps the order a scan meets them in.
        let session = || {
            let dir = tempfile::tempdir().unwrap();
            let display = UnixListener::bind(dir.path().join("wayland-7")).unwrap();
            let sockets = ["a", "b"].map(|name| {
                let instance = dir.path().join("hypr").join(name);
                std::fs::create_dir_all(&instance).unwrap();
                instance.join(".socket.sock")
            });
            (dir, display, sockets)
        };
        let run = |case: &str, runtime: &Path, expected: &str, vars: &[(&str, &str)]| {
            assert_child_passed(
                &format!("{case} {expected} {vars:?}"),
                session_child(RECOVERY_TEST, case, runtime)
                    .env("WAYLAND_DISPLAY", runtime.join("wayland-7"))
                    .env(EXPECTED_ENV, expected)
                    .envs(vars.iter().copied()),
            );
        };
        let stale = &[("HYPRLAND_INSTANCE_SIGNATURE", "stale")][..];
        let dead = &[("HYPRLAND_INSTANCE_SIGNATURE", "a")][..];
        let unset = &[("XDG_CURRENT_DESKTOP", "Hyprland")][..];

        // A missing, dead or unset signature.
        let (dir, _display, sockets) = session();
        drop(UnixListener::bind(&sockets[0]).unwrap());
        serve(&sockets[1], 1);
        let session_desktop = &[("XDG_SESSION_DESKTOP", "Hyprland")][..];
        let live = &[("HYPRLAND_INSTANCE_SIGNATURE", "b")][..];
        for vars in [live, stale, dead, unset, session_desktop] {
            run("recovers", dir.path(), "1", vars);
        }

        for right in [0, 1] {
            // Another live compositor, newer than this session's.
            let (dir, _display, sockets) = session();
            serve(&sockets[right], 2);
            let _foreign = foreign_listener(dir.path(), &sockets[1 - right]);
            for vars in [stale, unset] {
                run("recovers", dir.path(), "2", vars);
            }

            // A socket that refuses a stream connection.
            let (dir, _display, sockets) = session();
            serve(&sockets[right], 3);
            let _datagram = UnixDatagram::bind(&sockets[1 - right]).unwrap();
            for vars in [stale, unset] {
                run("recovers", dir.path(), "3", vars);
            }
        }

        // Only another compositor is live.
        let (dir, _display, sockets) = session();
        drop(UnixListener::bind(&sockets[0]).unwrap());
        let _foreign = foreign_listener(dir.path(), &sockets[1]);
        run("unmatched", dir.path(), "/hypr/stale/.socket.sock", stale);
        run("unmatched", dir.path(), "/hypr/a/.socket.sock", dead);
        run(
            "unmatched",
            dir.path(),
            "missing HYPRLAND_INSTANCE_SIGNATURE",
            &[],
        );
        run(
            "foreign_signature",
            dir.path(),
            "name different compositor processes",
            &[("HYPRLAND_INSTANCE_SIGNATURE", "b")],
        );

        // A desktop name without this session's IPC keeps the generic routes.
        let (empty, _display, _) = session();
        for runtime in [empty.path(), dir.path()] {
            for name in ["XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP"] {
                run("named_only", runtime, "", &[(name, "Hyprland")]);
            }
        }
    }

    #[test]
    fn hyprland_list_windows_requires_valid_wayland_display_and_keeps_empty_desktop() {
        use std::os::unix::net::UnixListener;
        use std::process::Command;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        const CASE_ENV: &str = "CUA_TEST_HYPRLAND_LIST_CASE";
        const TEST_PATH: &str =
            "wayland::hyprland::tests::hyprland_list_windows_requires_valid_wayland_display_and_keeps_empty_desktop";

        if let Ok(case) = std::env::var(CASE_ENV) {
            match case.as_str() {
                "unset"
                | "unset_with_x11_display"
                | "empty"
                | "missing_socket"
                | "declared_missing_socket" => {
                    let err = crate::wayland::list_windows_checked(None).unwrap_err();
                    let message = format!("{err:#}");
                    assert!(
                        message.contains("Hyprland window enumeration unavailable")
                            && message.contains("WAYLAND_DISPLAY"),
                        "case={case}: {message}"
                    );
                }
                "parent_dir" | "traversal" => {
                    let err = crate::wayland::list_windows_checked(None).unwrap_err();
                    let message = format!("{err:#}");
                    assert!(
                        message.contains("Hyprland window enumeration unavailable")
                            && message.contains("invalid WAYLAND_DISPLAY socket name"),
                        "case={case}: {message}"
                    );
                }
                "stale_sig_other_desktop_x11" => {
                    let err = crate::wayland::list_windows_checked(None).unwrap_err();
                    let message = format!("{err:#}");
                    assert!(
                        message.contains("X11 window enumeration unavailable"),
                        "case={case}: {message}"
                    );
                }
                "valid_empty_desktop" => {
                    let windows = crate::wayland::list_windows_checked(None).unwrap();
                    assert!(windows.is_empty(), "{windows:?}");
                }
                other => panic!("unexpected test case: {other}"),
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path();
        let _display = UnixListener::bind(runtime.join("wayland-7")).unwrap();
        let live_dir = runtime.join("hypr").join("live");
        std::fs::create_dir_all(&live_dir).unwrap();
        let _live = UnixListener::bind(live_dir.join(".socket.sock")).unwrap();

        let run = |case: &str, display: Option<&str>, sig: &str, extra: &[(&str, &str)]| {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", TEST_PATH, "--nocapture"])
                .env_clear()
                .env("HOME", runtime)
                .env(CASE_ENV, case)
                .env("CUA_DRIVER_RS_ENABLE_WAYLAND", "1")
                .env("XDG_RUNTIME_DIR", runtime)
                .env("HYPRLAND_INSTANCE_SIGNATURE", sig);
            if let Some(display) = display {
                child.env("WAYLAND_DISPLAY", display);
            }
            for (key, value) in extra {
                child.env(key, value);
            }
            if let Some(ld_library_path) = std::env::var_os("LD_LIBRARY_PATH") {
                child.env("LD_LIBRARY_PATH", ld_library_path);
            }
            child.output().unwrap()
        };
        let assert_passed = |case: &str, result: std::process::Output| {
            assert!(result.status.success(), "case={case}: {result:?}");
            assert!(
                String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "case={case}: {result:?}"
            );
        };

        for (case, display, sig, extra) in [
            ("unset", None, "live", &[][..]),
            (
                "unset_with_x11_display",
                None,
                "live",
                &[("DISPLAY", ":9999999")][..],
            ),
            ("empty", Some(""), "live", &[][..]),
            ("parent_dir", Some(".."), "live", &[][..]),
            ("traversal", Some("../wayland-7"), "live", &[][..]),
            ("missing_socket", Some("missing-wayland"), "live", &[][..]),
            (
                "declared_missing_socket",
                Some("missing-wayland"),
                "stale",
                &[("XDG_CURRENT_DESKTOP", "Hyprland")][..],
            ),
            (
                "stale_sig_other_desktop_x11",
                None,
                "stale",
                &[("DISPLAY", ":9999999"), ("XDG_CURRENT_DESKTOP", "XFCE")][..],
            ),
        ] {
            assert_passed(case, run(case, display, sig, extra));
        }

        let empty_dir = runtime.join("hypr").join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let empty_socket = empty_dir.join(".socket.sock");
        let empty_listener = UnixListener::bind(&empty_socket).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_thread = Arc::clone(&done);
        let server = std::thread::spawn(move || {
            let mut served = 0usize;
            for stream in empty_listener.incoming() {
                if done_thread.load(Ordering::SeqCst) {
                    break;
                }
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0u8; 64];
                let count = match stream.read(&mut request) {
                    Ok(count) => count,
                    Err(_) if done_thread.load(Ordering::SeqCst) => break,
                    Err(_) => continue,
                };
                if count == 0 {
                    // Peer-attestation probes connect without sending a command.
                    if done_thread.load(Ordering::SeqCst) {
                        break;
                    }
                    continue;
                }
                let command = std::str::from_utf8(&request[..count]).unwrap();
                assert!(
                    command == "j/monitors" || command == "j/clients",
                    "unexpected Hyprland IPC command: {command}"
                );
                stream.write_all(b"[]").unwrap();
                served += 1;
                if served == 2 {
                    break;
                }
            }
        });
        let output = run("valid_empty_desktop", Some("wayland-7"), "empty", &[]);
        done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&empty_socket);
        server.join().unwrap();
        assert_passed("valid_empty_desktop", output);
    }

    #[test]
    fn instance_scan_skips_symlinks_and_invalid_names_and_reports_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path();
        let hypr = runtime.join("hypr");
        assert!(instance_dirs(runtime).is_empty());
        let mut listeners = Vec::new();
        for name in ["live", "bad-name", "linked_socket", "no_socket"] {
            std::fs::create_dir_all(hypr.join(name)).unwrap();
        }
        for name in ["live", "bad-name"] {
            listeners.push(UnixListener::bind(hypr.join(name).join(IPC_SOCKET)).unwrap());
        }
        std::os::unix::fs::symlink(hypr.join("live"), hypr.join("linked_dir")).unwrap();
        std::os::unix::fs::symlink(
            hypr.join("live").join(IPC_SOCKET),
            hypr.join("linked_socket").join(IPC_SOCKET),
        )
        .unwrap();
        std::fs::write(hypr.join("no_socket").join(IPC_SOCKET), "").unwrap();
        assert_eq!(instance_dirs(runtime), [hypr.join("live")]);

        let linked_runtime = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&hypr, linked_runtime.path().join("hypr")).unwrap();
        assert!(instance_dirs(linked_runtime.path()).is_empty());

        let own_pid = Some(std::process::id() as libc::pid_t);
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(scan_instances(runtime, deadline, own_pid)
            .unwrap()
            .is_some());
        for wayland_peer in [own_pid, None] {
            let expired = scan_instances(runtime, Instant::now(), wayland_peer).unwrap_err();
            assert!(is_query_timeout(&expired), "{expired:#}");
        }
    }
}
