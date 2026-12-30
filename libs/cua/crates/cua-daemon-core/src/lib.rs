//! The cua SDK runtime and the typed daemon client: everything of `cua-daemon`
//! except the server. `cua-sdk` depends on this crate alone; `cua-daemon`
//! re-exports it and adds the daemon server (`cua daemon`).
//!
//! - [`Runtime`] is *the* SDK runtime: one [`cua_sandbox_core::Sandboxes`]
//!   (local, direct, your own cloud), cached sandbox handles and spacesd
//!   connections. `cua-sdk` embeds it in-process
//!   (`Cua::embedded`); the daemon hosts the same value.
//! - The server (`cua.daemon.v1` over a Unix socket or loopback, the env
//!   passthrough, the media bridge) is in `cua-daemon`, which builds on this
//!   crate.
//! - [`client::DaemonClient`] is the typed client `Cua::connect` uses.
//!
//! Errors cross the wire as `google.rpc.Status` with a packed
//! `cua.daemon.v1.DaemonErrorInfo`; both sides use [`Error`], so embedded
//! and daemon topologies fail identically.

use cua_proto::daemon::v1::{DaemonErrorInfo, DaemonErrorReason};
use prost::Message;
use std::path::PathBuf;

#[cfg(feature = "client")]
pub mod client;
#[cfg(feature = "byoc")]
#[doc(hidden)]
pub mod cloud_sweep;
#[doc(hidden)]
pub mod convert;
pub mod doctor;
/// Extension points for the Keyvault, the Cua Volume and teleport (Cua
/// Spaces).
#[cfg(feature = "spaces")]
pub mod extension;
pub mod fd_guard;
pub mod guard;
pub mod guest_identity;
pub mod identity;
pub mod local;
#[cfg(feature = "spaces")]
pub mod machine_doctor;
pub mod maintenance;
pub mod pool;
#[doc(hidden)]
pub mod runtime;
pub mod service_grants;
pub mod share_types;
pub mod shares;
/// Routes of public TCP shares and the share settings (from `cua-share`).
pub use cua_share::route as share_route;
pub use share_types::{
    ShareAccess, ShareCheck, ShareInfo, ShareSettingsInfo, ShareTarget, ShareTcp, ShareWaiting,
    TcpShareOptions,
};
#[cfg(feature = "spaces")]
pub mod share_hub;
#[cfg(feature = "spaces")]
#[doc(hidden)]
pub mod share_link;
/// VMs and containers failed Space creates left behind.
#[cfg(feature = "spaces")]
pub mod space_orphans;
pub mod storage;

pub use convert::{
    build_from_pb, build_to_pb, info_to_pb, probe_from_pb, probe_to_pb, provider_from_pb,
    provider_to_pb, registry_secret_from_pb, registry_secret_to_pb, sidecar_from_pb, sidecar_to_pb,
};
#[cfg(feature = "spaces")]
pub use cua_spaces;
pub use runtime::{
    CreateRequest, ForwardInfo, LIST_CLOUD_TIMEOUT, Listing, PoolInfo, Runtime, RuntimeConfig,
    SandboxRecord, SpacesdAttachment, contrib_provider_names, location_of,
};

/// The released cua SDK version this daemon was built as (reported by
/// `GetInfo` and the discovery file; see build.rs).
pub const VERSION: &str = env!("CUA_DAEMON_VERSION");

/// Type URL of a packed `DaemonErrorInfo`.
pub const ERROR_INFO_TYPE_URL: &str = "type.googleapis.com/cua.daemon.v1.DaemonErrorInfo";

/// Every failure of the SDK runtime, in both topologies.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Bad input.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// No such sandbox, forward or bridge.
    #[error("not found: {0}")]
    NotFound(String),
    /// A bare sandbox name matches sandboxes in more than one location.
    #[error("ambiguous sandbox name: {message}")]
    AmbiguousSandbox {
        /// The message (it names the candidates too).
        message: String,
        /// The qualified refs the name matches (`local:box`, `cloud:box`).
        candidates: Vec<String>,
    },
    /// A location, kind or runtime that does not exist, or a combination
    /// that does not; `valid` lists the accepted values for `axis`.
    #[error("invalid placement: {message}")]
    InvalidPlacement {
        /// The message (it lists the valid values too).
        message: String,
        /// `on`, `kind`, `runtime` or `image`.
        axis: String,
        /// The accepted values.
        valid: Vec<String>,
    },
    /// Provider not configured (for example a missing provider credential).
    #[error("provider not configured: {0}")]
    ProviderNotConfigured(String),
    /// The provider or this build cannot do this.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// No cua-spacesd answered.
    #[error("cua-spacesd is not available: {0}")]
    SpacesdNotAvailable(String),
    /// A deadline elapsed.
    #[error("timed out: {0}")]
    Timeout(String),
    /// Your own cloud account refused or failed a call (the message names
    /// the cloud's error).
    #[error("your cloud: {0}")]
    Cloud(String),
    /// Local runtime failure.
    #[error("local runtime: {0}")]
    Runtime(String),
    /// spacesd failure.
    #[error("env: {0}")]
    Env(String),
    /// HTTP failure talking to a sandbox service.
    #[error("http: {0}")]
    Http(String),
    /// Missing or wrong token.
    #[error("unauthenticated: {0}")]
    Unauthenticated(String),
    /// Signed in, but not allowed (the relay refused this account: a Space
    /// shared with you is not yours to rename). Signing in again does not
    /// help, unlike [`Error::Unauthenticated`].
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    /// Could not reach the daemon.
    #[error("daemon transport: {0}")]
    Transport(String),
    /// No daemon listens at the address (a refused or missing socket, or a
    /// discovery file left by a daemon that exited). The message is
    /// [`DAEMON_NOT_RUNNING`]. Client-side only: never sent on the wire.
    #[error("{0}")]
    DaemonNotRunning(String),
    /// The Space's spacesd lacks a feature the call needs.
    #[error("capability missing: {0}")]
    CapabilityMissing(String),
    /// A host-side prerequisite is not available.
    #[error("host capability missing: {0}")]
    HostCapabilityMissing(String),
    /// The teleport consent gate refused.
    #[error("teleport refused: {0}")]
    TeleportRefused(String),
    /// Not enough free disk space for a pull, build or VM create.
    #[error("insufficient disk: {0}")]
    InsufficientDisk(String),
    /// This host has no room for another Space now (VM memory or CPU
    /// limit, or the machine is low on memory).
    #[error("host capacity: {0}")]
    HostCapacity(String),
    /// The create was cancelled; what it made is gone.
    #[error("cancelled: {0}")]
    Cancelled(String),
    /// Bug or I/O failure.
    #[error("internal: {0}")]
    Internal(String),
}

/// Result alias.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// The wire reason.
    pub fn reason(&self) -> DaemonErrorReason {
        use DaemonErrorReason as R;
        match self {
            Error::InvalidArgument(_) => R::InvalidArgument,
            Error::NotFound(_) => R::NotFound,
            Error::AmbiguousSandbox { .. } => R::AmbiguousSandbox,
            Error::InvalidPlacement { .. } => R::InvalidPlacement,
            Error::ProviderNotConfigured(_) => R::ProviderNotConfigured,
            Error::Unsupported(_) => R::Unsupported,
            Error::SpacesdNotAvailable(_) => R::SpacesdNotAvailable,
            Error::Timeout(_) => R::Timeout,
            Error::Cloud(_) => R::Cloud,
            Error::Runtime(_) => R::Runtime,
            Error::Env(_) => R::Env,
            Error::Http(_) => R::Http,
            Error::Unauthenticated(_) => R::Unauthenticated,
            Error::PermissionDenied(_) => R::PermissionDenied,
            Error::CapabilityMissing(_) => R::CapabilityMissing,
            Error::HostCapabilityMissing(_) => R::HostCapabilityMissing,
            Error::TeleportRefused(_) => R::TeleportRefused,
            Error::InsufficientDisk(_) => R::InsufficientDisk,
            Error::HostCapacity(_) => R::HostCapacity,
            Error::Cancelled(_) => R::Cancelled,
            Error::Transport(_) | Error::DaemonNotRunning(_) | Error::Internal(_) => R::Internal,
        }
    }

    /// The message without the variant prefix.
    pub fn message(&self) -> &str {
        match self {
            Error::InvalidArgument(m)
            | Error::NotFound(m)
            | Error::ProviderNotConfigured(m)
            | Error::Unsupported(m)
            | Error::SpacesdNotAvailable(m)
            | Error::Timeout(m)
            | Error::Cloud(m)
            | Error::Runtime(m)
            | Error::Env(m)
            | Error::Http(m)
            | Error::Unauthenticated(m)
            | Error::PermissionDenied(m)
            | Error::Transport(m)
            | Error::DaemonNotRunning(m)
            | Error::CapabilityMissing(m)
            | Error::HostCapabilityMissing(m)
            | Error::TeleportRefused(m)
            | Error::InsufficientDisk(m)
            | Error::HostCapacity(m)
            | Error::Cancelled(m)
            | Error::Internal(m)
            | Error::AmbiguousSandbox { message: m, .. }
            | Error::InvalidPlacement { message: m, .. } => m,
        }
    }

    /// The qualified candidates of [`Error::AmbiguousSandbox`] (empty for
    /// every other error).
    pub fn candidates(&self) -> &[String] {
        match self {
            Error::AmbiguousSandbox { candidates, .. } => candidates,
            _ => &[],
        }
    }

    fn from_reason(
        reason: DaemonErrorReason,
        m: String,
        metadata: &std::collections::HashMap<String, String>,
    ) -> Self {
        use DaemonErrorReason as R;
        match reason {
            R::AmbiguousSandbox => Error::AmbiguousSandbox {
                message: m,
                candidates: metadata
                    .get("candidates")
                    .map(|c| {
                        c.split(',')
                            .map(str::trim)
                            .filter(|c| !c.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            R::InvalidPlacement => Error::InvalidPlacement {
                message: m,
                axis: metadata.get("axis").cloned().unwrap_or_default(),
                valid: metadata
                    .get("valid")
                    .map(|c| {
                        c.split(',')
                            .map(str::trim)
                            .filter(|c| !c.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            R::InvalidArgument => Error::InvalidArgument(m),
            R::NotFound => Error::NotFound(m),
            R::ProviderNotConfigured => Error::ProviderNotConfigured(m),
            R::Unsupported => Error::Unsupported(m),
            R::SpacesdNotAvailable => Error::SpacesdNotAvailable(m),
            R::Timeout => Error::Timeout(m),
            R::Cloud => Error::Cloud(m),
            R::Runtime => Error::Runtime(m),
            R::Env => Error::Env(m),
            R::Http => Error::Http(m),
            R::Unauthenticated => Error::Unauthenticated(m),
            R::PermissionDenied => Error::PermissionDenied(m),
            R::CapabilityMissing => Error::CapabilityMissing(m),
            R::HostCapabilityMissing => Error::HostCapabilityMissing(m),
            R::TeleportRefused => Error::TeleportRefused(m),
            R::InsufficientDisk => Error::InsufficientDisk(m),
            R::HostCapacity => Error::HostCapacity(m),
            R::Cancelled => Error::Cancelled(m),
            R::Internal | R::Unspecified => Error::Internal(m),
        }
    }

    /// Encodes as a `tonic::Status` with a packed `DaemonErrorInfo`.
    ///
    /// The message travels three times (the status message and two copies in
    /// its details), in headers a peer may refuse above 16 KiB: an engine's
    /// several-KiB error (a failed container start names every mount) broke
    /// the connection, which a client reported as "the daemon stopped". It is
    /// cut here ([`cap_message`]), as are the lists beside it
    /// ([`cap_list`]), and logged whole.
    pub fn to_status(&self) -> tonic::Status {
        use tonic::Code;
        let full = self.message();
        let message = cap_message(full);
        if message.len() != full.len() {
            tracing::warn!(chars = full.chars().count(), error = %full, "an error too long for a status was cut");
        }
        let code = match self {
            Error::InvalidArgument(_) | Error::InvalidPlacement { .. } => Code::InvalidArgument,
            Error::NotFound(_) => Code::NotFound,
            Error::AmbiguousSandbox { .. } => Code::FailedPrecondition,
            Error::ProviderNotConfigured(_) => Code::FailedPrecondition,
            Error::Unsupported(_) => Code::Unimplemented,
            Error::SpacesdNotAvailable(_) => Code::Unavailable,
            Error::Timeout(_) => Code::DeadlineExceeded,
            Error::Unauthenticated(_) => Code::Unauthenticated,
            Error::CapabilityMissing(_) | Error::HostCapabilityMissing(_) => {
                Code::FailedPrecondition
            }
            Error::TeleportRefused(_) | Error::PermissionDenied(_) => Code::PermissionDenied,
            Error::InsufficientDisk(_) | Error::HostCapacity(_) => Code::ResourceExhausted,
            Error::Cancelled(_) => Code::Cancelled,
            Error::Cloud(_) | Error::Runtime(_) | Error::Env(_) | Error::Http(_) => Code::Aborted,
            Error::Transport(_) | Error::DaemonNotRunning(_) | Error::Internal(_) => Code::Internal,
        };
        let mut metadata = std::collections::HashMap::new();
        if let Error::AmbiguousSandbox { candidates, .. } = self {
            metadata.insert("candidates".to_string(), cap_list(candidates));
        }
        if let Error::InvalidPlacement { axis, valid, .. } = self {
            metadata.insert("axis".to_string(), axis.clone());
            metadata.insert("valid".to_string(), cap_list(valid));
        }
        let info = DaemonErrorInfo {
            reason: self.reason() as i32,
            message: message.clone(),
            metadata,
        };
        let rpc = cua_spacesd_client::error::RpcStatus {
            code: code as i32,
            message: message.clone(),
            details: vec![pbjson_types::Any {
                type_url: ERROR_INFO_TYPE_URL.into(),
                value: info.encode_to_vec().into(),
            }],
        };
        tonic::Status::with_details(code, message, rpc.encode_to_vec().into())
    }

    /// Decodes a status produced by [`Error::to_status`]; statuses without
    /// details map by code.
    pub fn from_status(status: &tonic::Status) -> Self {
        if let Ok(rpc) = cua_spacesd_client::error::RpcStatus::decode(status.details())
            && let Some(any) = rpc
                .details
                .iter()
                .find(|a| a.type_url.ends_with("cua.daemon.v1.DaemonErrorInfo"))
            && let Ok(info) = DaemonErrorInfo::decode(any.value.as_ref())
        {
            let reason = DaemonErrorReason::try_from(info.reason).unwrap_or_default();
            return Self::from_reason(reason, info.message, &info.metadata);
        }
        let m = status.message().to_string();
        match status.code() {
            tonic::Code::Unauthenticated => Error::Unauthenticated(m),
            tonic::Code::PermissionDenied => Error::PermissionDenied(m),
            tonic::Code::NotFound => Error::NotFound(m),
            tonic::Code::InvalidArgument => Error::InvalidArgument(m),
            tonic::Code::Unimplemented => Error::Unsupported(m),
            tonic::Code::DeadlineExceeded => Error::Timeout(m),
            tonic::Code::Unavailable => Error::Transport(m),
            tonic::Code::Cancelled => Error::Cancelled(m),
            _ => Error::Internal(m),
        }
    }
}

impl From<tonic::Status> for Error {
    fn from(s: tonic::Status) -> Self {
        Error::from_status(&s)
    }
}

impl From<cua_sandbox_core::Error> for Error {
    fn from(e: cua_sandbox_core::Error) -> Self {
        use cua_sandbox_core::Error as E;
        let m = e.to_string();
        match e {
            E::InvalidArgument(a) => Error::InvalidArgument(a),
            E::CloudEnded => Error::Unsupported(m),
            E::InvalidPlacement(p) => Error::from(p),
            E::NotFound(_) => Error::NotFound(m),
            E::AmbiguousSandbox {
                candidates,
                message,
                ..
            } => Error::AmbiguousSandbox {
                message,
                candidates,
            },
            E::ProviderNotConfigured(p) => Error::ProviderNotConfigured(match p {
                cua_sandbox_core::ProviderKind::Local => {
                    "local runtimes are not available in this build yet".into()
                }
                cua_sandbox_core::ProviderKind::Direct
                | cua_sandbox_core::ProviderKind::Contrib => m,
            }),
            E::ContribNotConfigured(c) => Error::ProviderNotConfigured(c),
            E::Unsupported { .. } => Error::Unsupported(m),
            E::SpacesdNotAvailable { .. } => Error::SpacesdNotAvailable(m),
            E::Timeout(t) => Error::Timeout(t),
            E::Http(h) => Error::Http(h),
            E::UnsupportedImage(u) => Error::Unsupported(u),
            E::Runtime(cua_sandbox_core::RuntimeError::UnsupportedImage(u)) => {
                Error::Unsupported(u)
            }
            E::Runtime(cua_sandbox_core::RuntimeError::InvalidPlacement(p)) => Error::from(p),
            E::Runtime(cua_sandbox_core::RuntimeError::InsufficientDisk(d)) => {
                Error::InsufficientDisk(d)
            }
            E::Runtime(cua_sandbox_core::RuntimeError::HostCapacity(m)) => Error::HostCapacity(m),
            E::Runtime(cua_sandbox_core::RuntimeError::InvalidArgument(a)) => {
                Error::InvalidArgument(a)
            }
            E::Runtime(r @ cua_sandbox_core::RuntimeError::Unsupported { .. }) => {
                Error::Unsupported(r.to_string())
            }
            E::Runtime(r) => Error::Runtime(r.to_string()),
            E::Env(env) => Error::from(env),
            E::Mcp(_) => Error::Http(m),
            E::Cloud(c) => Error::Cloud(c),
            E::Io(_) | E::Json(_) => Error::Internal(m),
            E::Cancelled(c) => Error::Cancelled(c),
        }
    }
}

impl From<cua_sandbox_core::placement::PlacementError> for Error {
    fn from(p: cua_sandbox_core::placement::PlacementError) -> Self {
        Error::InvalidPlacement {
            message: p.message,
            axis: p.axis.as_str().to_string(),
            valid: p.valid,
        }
    }
}

impl From<cua_spacesd_client::Error> for Error {
    fn from(e: cua_spacesd_client::Error) -> Self {
        match e {
            cua_spacesd_client::Error::SpacesdNotAvailable { .. } => {
                Error::SpacesdNotAvailable(e.to_string())
            }
            cua_spacesd_client::Error::Unauthenticated(_) => Error::Unauthenticated(e.to_string()),
            cua_spacesd_client::Error::InvalidEndpoint(m) => Error::InvalidArgument(m),
            cua_spacesd_client::Error::Timeout(_)
            | cua_spacesd_client::Error::DesktopNotReady(_) => Error::Timeout(e.to_string()),
            cua_spacesd_client::Error::Transport(_) => Error::Transport(e.to_string()),
            other => Error::Env(other.to_string()),
        }
    }
}

#[cfg(feature = "spaces")]
impl From<cua_spaces::Error> for Error {
    fn from(e: cua_spaces::Error) -> Self {
        use cua_spaces::Error as E;
        let m = e.to_string();
        match e {
            E::InvalidArgument(a) => Error::InvalidArgument(a),
            E::NotFound(_) => Error::NotFound(m),
            E::SpacesdNotAvailable { .. } => Error::SpacesdNotAvailable(m),
            E::CapabilityMissing { .. } | E::HostTooOld(_) => Error::CapabilityMissing(m),
            E::HostCapabilityMissing { .. } => Error::HostCapabilityMissing(m),
            E::WrongProvider { .. } | E::Unsupported(_) => Error::Unsupported(m),
            // Both are a consent gate saying no; the message names which (a
            // teleport's own words: this error says "teleport refused:" itself).
            E::TeleportRefused(why) => Error::TeleportRefused(why),
            E::LoginRefused(_) => Error::TeleportRefused(m),
            E::Timeout(_) => Error::Timeout(m),
            E::Cancelled(c) => Error::Cancelled(c),
            E::Env(env) => Error::from(env),
            E::Sandbox(s) => Error::from(s),
            E::Transfer(_) | E::Agent(_) | E::Stream(_) => Error::Env(m),
            // A build step failed: the message has its command, exit code
            // and last output.
            E::Build { .. } => Error::Runtime(m),
            E::Io(_) | E::Json(_) => Error::Internal(m),
            E::Mcp(_) => Error::Http(m),
            E::Relay(r) => match r {
                // Signed out or expired: sign in again.
                cua_host::Error::Unauthenticated(_) => Error::Unauthenticated(m),
                // Signed in, but the relay refused this account.
                cua_host::Error::PermissionDenied(_) => Error::PermissionDenied(m),
                cua_host::Error::NotFound(_) => Error::NotFound(m),
                cua_host::Error::InvalidArgument(_) => Error::InvalidArgument(m),
                _ => Error::Http(m),
            },
            // A host at capacity: the create cannot run there now.
            E::LimitExceeded(_) => Error::Unsupported(m),
            E::AmbiguousHost { choices, .. } => Error::AmbiguousSandbox {
                message: m,
                candidates: choices,
            },
            E::Extension { kind, .. } => match kind {
                "not_found" => Error::NotFound(m),
                "forbidden" | "not_confirmed" => Error::Unauthenticated(m),
                "volume_backend" | "drive_backend" => Error::Env(m),
                _ => Error::InvalidArgument(m),
            },
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Internal(e.to_string())
    }
}

/// `~/.cua` (or `$CUA_HOME`).
pub fn cua_home() -> PathBuf {
    cua_home::cua_home()
}

/// Default daemon socket, `~/.cua/cua.sock`.
pub fn default_socket_path() -> PathBuf {
    cua_home().join("cua.sock")
}

/// Default discovery file, `~/.cua/daemon.json` (mode 0600): pid, socket,
/// loopback URL and token of the running daemon.
pub fn default_discovery_path() -> PathBuf {
    cua_home().join("daemon.json")
}

/// One daemon per home: an exclusive lock on `daemon.lock` next to the
/// discovery file, held for the life of the process (the OS drops it when
/// the process ends, however it ends). A daemon started while another still
/// runs for the same home (an app restarting its daemon while the old one
/// winds down) waits for it, then refuses: two daemons would serve the same
/// Spaces, state and Keyvault socket.
#[derive(Debug)]
pub struct InstanceLock {
    _file: Option<std::fs::File>,
    locked: bool,
    path: PathBuf,
    #[cfg(unix)]
    id: Option<(u64, u64)>,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // Explicitly unlock the open file description before closing the fd so
        // a concurrently forked child that still holds a duplicated fd until
        // exec cannot keep the lock held.
        if self.locked
            && let Some(file) = self._file.as_ref()
        {
            let _ = file.unlock();
        }
    }
}

/// The `(st_dev, st_ino)` identity of `path` itself (does not follow a final
/// symlink), or `None` when it does not exist or cannot be stat'd.
#[cfg(unix)]
pub fn file_id(path: &std::path::Path) -> Option<(u64, u64)> {
    std::fs::symlink_metadata(path).ok().map(metadata_file_id)
}

/// The `(st_dev, st_ino)` identity of `path` (following symlinks), or `None`
/// when it does not exist or cannot be stat'd.
#[cfg(unix)]
pub fn target_file_id(path: &std::path::Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(metadata_file_id)
}

#[cfg(unix)]
fn metadata_file_id(meta: std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

/// Snapshot of a directory's identity so background tasks stop writing when a
/// daemon's home is removed or replaced from under it.
#[derive(Clone, Copy, Debug)]
pub struct DirIdentity {
    #[cfg(unix)]
    id: Option<(u64, u64)>,
}

impl DirIdentity {
    /// Records the current identity of `dir` (`None` if absent).
    pub fn capture(dir: &std::path::Path) -> Self {
        #[cfg(not(unix))]
        let _ = dir;
        Self {
            #[cfg(unix)]
            id: target_file_id(dir),
        }
    }

    /// Whether `dir` still exists as a directory and, on Unix when an identity
    /// was captured at start, still resolves to the same `(st_dev, st_ino)`.
    pub fn is_intact(&self, dir: &std::path::Path) -> bool {
        if !dir.is_dir() {
            return false;
        }
        #[cfg(unix)]
        {
            self.id.is_none_or(|id| target_file_id(dir) == Some(id))
        }
        #[cfg(not(unix))]
        {
            true
        }
    }
}

fn read_lock_pid(pid_path: &std::path::Path) -> Option<u32> {
    std::fs::read_to_string(pid_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

fn write_lock_pid(file: &mut std::fs::File, pid_path: &std::path::Path, pid: u32) {
    let text = pid.to_string();
    #[cfg(unix)]
    {
        use std::io::{Seek, SeekFrom, Write};
        let _ = pid_path;
        if file.set_len(0).is_ok()
            && file.seek(SeekFrom::Start(0)).is_ok()
            && file.write_all(text.as_bytes()).is_ok()
        {
            let _ = file.flush();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        let _ = std::fs::write(pid_path, text);
    }
}

/// The daemon holding an [`InstanceLock`] (its pid, when it wrote one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceHeld {
    /// The lock file.
    pub path: PathBuf,
    /// The pid its holder wrote.
    pub pid: Option<u32>,
}

/// Where the holder of the lock at `lock` writes its pid. A Windows lock is
/// mandatory: no other handle can read the locked file, so the pid goes in
/// `daemon.lock.pid` beside it. Elsewhere the lock is advisory and the pid
/// is in the lock file itself.
fn instance_pid_path(lock: &std::path::Path) -> PathBuf {
    if cfg!(windows) {
        let mut p = lock.as_os_str().to_owned();
        p.push(".pid");
        PathBuf::from(p)
    } else {
        lock.to_path_buf()
    }
}

impl std::fmt::Display for InstanceHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.pid {
            Some(pid) => write!(f, "another cua daemon (pid {pid}) runs for this home"),
            None => write!(f, "another cua daemon runs for this home"),
        }?;
        write!(
            f,
            " (it holds {}); stop it with `cua daemon stop` first",
            self.path.display()
        )
    }
}

impl InstanceLock {
    /// The lock of the default home.
    pub fn path() -> PathBuf {
        cua_home().join("daemon.lock")
    }

    /// The holder of `path` when another handle currently holds the exclusive
    /// lock (non-blocking), or `None` when the lock is free or absent.
    pub fn holder(path: &std::path::Path) -> Option<InstanceHeld> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .ok()?;
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                None
            }
            Err(std::fs::TryLockError::WouldBlock) => Some(InstanceHeld {
                path: path.to_path_buf(),
                pid: read_lock_pid(&instance_pid_path(path)),
            }),
            Err(std::fs::TryLockError::Error(_)) => None,
        }
    }

    /// Whether the lock file on disk is still the same inode this handle
    /// locked (always `true` when no OS file lock is held).
    pub fn is_current(&self) -> bool {
        if self._file.is_none() {
            return true;
        }
        #[cfg(unix)]
        {
            self.id
                .is_none_or(|id| target_file_id(&self.path) == Some(id))
        }
        #[cfg(not(unix))]
        {
            self.path.exists()
        }
    }

    /// Takes the lock at `path`, waiting up to `wait` for a daemon that
    /// holds it to exit.
    pub fn acquire(
        path: &std::path::Path,
        wait: std::time::Duration,
    ) -> std::result::Result<Self, InstanceHeld> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let pid_path = instance_pid_path(path);
        let held = || InstanceHeld {
            path: path.to_path_buf(),
            pid: read_lock_pid(&pid_path),
        };
        let deadline = std::time::Instant::now() + wait;
        #[cfg_attr(not(unix), allow(unused_mut, unused_variables))]
        let mut unlink_retries = 0u8;
        let mut file = loop {
            let file = match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
            {
                Ok(f) => f,
                // A home it cannot write: no guard rather than no daemon.
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "no single-instance lock");
                    return Ok(Self {
                        _file: None,
                        locked: false,
                        path: path.to_path_buf(),
                        #[cfg(unix)]
                        id: None,
                    });
                }
            };
            match file.try_lock() {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        let locked_id = file.metadata().ok().map(metadata_file_id);
                        if locked_id.is_some() && locked_id != target_file_id(path) {
                            // Unlinked or replaced while waiting: reopen so two
                            // processes never hold locks on different inodes.
                            let _ = file.unlock();
                            drop(file);
                            unlink_retries = unlink_retries.saturating_add(1);
                            if unlink_retries <= 16 || std::time::Instant::now() < deadline {
                                std::thread::sleep(std::time::Duration::from_millis(25));
                                continue;
                            }
                            return Err(held());
                        }
                    }
                    break file;
                }
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    drop(file);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(std::fs::TryLockError::WouldBlock) => return Err(held()),
                Err(std::fs::TryLockError::Error(e)) => {
                    tracing::warn!(path = %path.display(), error = %e, "no single-instance lock");
                    #[cfg(unix)]
                    let id = file.metadata().ok().map(metadata_file_id);
                    return Ok(Self {
                        _file: Some(file),
                        locked: false,
                        path: path.to_path_buf(),
                        #[cfg(unix)]
                        id,
                    });
                }
            }
        };
        write_lock_pid(&mut file, &pid_path, std::process::id());
        #[cfg(unix)]
        let id = file.metadata().ok().map(metadata_file_id);
        Ok(Self {
            _file: Some(file),
            locked: true,
            path: path.to_path_buf(),
            #[cfg(unix)]
            id,
        })
    }
}

/// The longest error message a status carries, in characters.
pub const MAX_STATUS_MESSAGE: usize = 2000;

/// The most header bytes an error message takes up in a status, all three
/// copies as they are encoded. With [`MAX_STATUS_LIST`] it leaves room for the
/// other headers below the 16 KiB a peer accepts.
const MAX_STATUS_MESSAGE_WIRE: usize = 11 * 1024;

/// The longest list (names, accepted values) a status carries, in bytes.
const MAX_STATUS_LIST: usize = 1024;

/// Header bytes `c` takes up in a status, in thirds of a byte: once
/// percent-encoded in `grpc-message` and twice in base64 in the details.
/// Characters outside ASCII take several times what a letter does.
fn status_thirds(c: char) -> usize {
    let bytes = c.len_utf8();
    let plain =
        c.is_ascii_graphic() && !matches!(c, '"' | '#' | '%' | '<' | '>' | '`' | '?' | '{' | '}');
    let percent_encoded = if plain { 1 } else { 3 * bytes };
    3 * percent_encoded + 2 * 4 * bytes
}

/// `message`, cut to [`MAX_STATUS_MESSAGE`] characters and
/// [`MAX_STATUS_MESSAGE_WIRE`] header bytes with what was dropped said, or as
/// it is when short enough.
fn cap_message(message: &str) -> String {
    let mut thirds = 0;
    let cut = message.char_indices().enumerate().find(|(n, (_, c))| {
        thirds += status_thirds(*c);
        *n == MAX_STATUS_MESSAGE || thirds > 3 * MAX_STATUS_MESSAGE_WIRE
    });
    let Some((_, (end, _))) = cut else {
        return message.to_string();
    };
    let (head, rest) = message.split_at(end);
    format!(
        "{head}... ({} more characters; the daemon's log has the whole message)",
        rest.chars().count()
    )
}

/// `items` joined by commas: the first ones that fit in [`MAX_STATUS_LIST`],
/// each whole.
fn cap_list(items: &[String]) -> String {
    let mut out = String::new();
    for item in items {
        if out.len() + 1 + item.len() > MAX_STATUS_LIST {
            break;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(item);
    }
    out
}

/// What every caller shows when no daemon listens: [`Error::DaemonNotRunning`].
pub const DAEMON_NOT_RUNNING: &str =
    "The Cua daemon isn't running. Start Cua, or run `cua daemon start`.";

/// What a caller shows when the daemon went away during its call (it
/// exited, crashed or was replaced): [`Error::DaemonNotRunning`].
pub const DAEMON_LOST: &str = "The Cua daemon stopped during this call (it exited, crashed or was \
     replaced). Cua Spaces starts it again; otherwise run `cua daemon start`, then try again.";

/// `~/.cua/daemon.starting`: the pid of a daemon that is starting (from its
/// spawn until its discovery file is written), so a client waits for it
/// instead of running a runtime of its own meanwhile.
pub fn default_starting_path() -> PathBuf {
    cua_home().join("daemon.starting")
}

/// The pid [`default_starting_path`] names when that process is alive
/// (never this process); a marker of a process that exited is removed.
pub fn starting_pid() -> Option<u32> {
    let path = default_starting_path();
    let pid: u32 = std::fs::read_to_string(&path).ok()?.trim().parse().ok()?;
    if pid == std::process::id() {
        return None;
    }
    if pid_alive(pid) {
        Some(pid)
    } else {
        let _ = std::fs::remove_file(&path);
        None
    }
}

/// Marks a daemon (`pid`) as starting until dropped
/// ([`default_starting_path`]).
pub struct StartingMarker {
    path: PathBuf,
    pid: u32,
}

impl StartingMarker {
    /// Writes the marker for `pid`.
    pub fn write(pid: u32) -> Self {
        let path = default_starting_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = write_private(&path, pid.to_string().as_bytes());
        Self { path, pid }
    }
}

impl Drop for StartingMarker {
    fn drop(&mut self) {
        // Only its own: a daemon started meanwhile keeps its marker.
        if std::fs::read_to_string(&self.path).is_ok_and(|s| s.trim() == self.pid.to_string()) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Contents of the discovery file.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Discovery {
    /// Daemon pid.
    pub pid: u32,
    /// Unix socket, when listening on one.
    pub socket_path: Option<String>,
    /// Loopback URL, when listening on one.
    pub loopback_url: Option<String>,
    /// Loopback bearer token.
    pub token: Option<String>,
    /// Daemon version.
    pub version: String,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery")
            .field("pid", &self.pid)
            .field("socket_path", &self.socket_path)
            .field("loopback_url", &self.loopback_url)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("version", &self.version)
            .finish()
    }
}

impl Discovery {
    /// Reads the discovery file.
    pub fn read(path: &std::path::Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// Writes the discovery file with owner-only permissions.
    pub fn write(&self, path: &std::path::Path) -> std::io::Result<()> {
        // The file holds the loopback bearer token: create it owner-only
        // from the start (no chmod window, no reuse of a planted temp file).
        write_private(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Whether a daemon accepts connections at the recorded address (the
    /// socket, else the loopback port). A connect probe, no RPC.
    pub fn listening(&self) -> bool {
        #[cfg(unix)]
        if let Some(s) = &self.socket_path {
            return socket_listening(std::path::Path::new(s));
        }
        self.loopback_url.as_deref().is_some_and(loopback_listening)
    }

    /// Whether the recorded daemon provably exited: its pid is not alive
    /// and nothing listens at its address. A live pid (even a reused one)
    /// or a listener is never stale.
    pub fn is_stale(&self) -> bool {
        self.pid != std::process::id() && !pid_alive(self.pid) && !self.listening()
    }
}

/// Whether `pid` is a live, non-zombie process. A zombie has already exited
/// and released its descriptors and file locks, so liveness and exit checks
/// treat it as gone.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        if pid > i32::MAX as u32 {
            return false;
        }
        // SAFETY: signal 0 probes existence without delivering a signal; pid is
        // verified positive and within `pid_t` range.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        let exists = rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        exists && !is_zombie(pid)
    }
    #[cfg(not(unix))]
    {
        cua_vmm::host::pid_alive(pid)
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn ps_is_zombie(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .trim_start()
                    .starts_with('Z')
        })
}

/// Whether `pid` is a zombie (`Z`) awaiting its parent's `wait`.
#[cfg(unix)]
pub fn is_zombie(pid: u32) -> bool {
    if pid <= 1 || pid > i32::MAX as u32 || pid == std::process::id() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        // `SZOMB` in Darwin's `<sys/proc.h>`. `proc_pidinfo` handles live
        // processes without spawning, and returns `0` for zombies on macOS;
        // fall back to `ps` only when `proc_pidinfo` does not return a record.
        const SZOMB: u32 = 5;
        // SAFETY: `proc_pidinfo` writes a `proc_bsdinfo` of the stated size.
        let status = unsafe {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid as libc::pid_t,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            );
            (n == size).then_some(info.pbi_status)
        };
        match status {
            Some(s) => s == SZOMB,
            None => ps_is_zombie(pid),
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                // Field 3 (after the parenthesised comm) is the process state.
                stat.rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().next())
                    .map(|s| s == "Z" || s == "X")
            })
            .unwrap_or(false)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
    {
        ps_is_zombie(pid)
    }
}

/// Whether `command` (a process's command line) runs a cua daemon:
/// `<dir>/cua daemon start ...` (`cua-local` on Local, or `cua-spaces-cli`).
#[cfg(unix)]
fn is_daemon_command(command: &str) -> bool {
    let Some(at) = command.find(" daemon start") else {
        return false;
    };
    // The executable path may hold spaces ("Cua Spaces.app"): its last
    // component is the program.
    std::path::Path::new(command[..at].trim())
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| matches!(n, "cua" | "cua-local" | "cua-spaces-cli"))
}

/// Whether the live process `pid` is a cua daemon (by its command line),
/// so a pid read earlier was not reused by another program.
#[cfg(unix)]
pub fn is_daemon_process(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && is_daemon_command(&String::from_utf8_lossy(&o.stdout)))
}

/// Ends the cua daemon process `pid` that did not exit when asked: SIGTERM,
/// then SIGKILL, waiting up to `grace` after each. A daemon that closed
/// its listeners on `Shutdown` but never exited kept holding the Keyvault
/// socket after an app update (trycua/cua#4950). Never signals this
/// process or one that is not a cua daemon. Returns whether `pid` is gone.
/// Blocking; call it off the async runtime.
#[cfg(unix)]
pub fn terminate_daemon(pid: u32, grace: std::time::Duration) -> bool {
    if pid <= 1 || pid == std::process::id() || pid > i32::MAX as u32 {
        return false;
    }
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        if !pid_alive(pid) {
            return true;
        }
        // Re-check before each signal so a pid reused between SIGTERM and
        // SIGKILL is never signalled.
        if !is_daemon_process(pid) {
            return !pid_alive(pid);
        }
        // SAFETY: plain kill(2) on a positive pid checked above.
        let rc = unsafe { libc::kill(pid as libc::pid_t, signal) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return true;
        }
        let deadline = std::time::Instant::now() + grace;
        while std::time::Instant::now() < deadline {
            if !pid_alive(pid) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    !pid_alive(pid)
}

/// The pid of the process listening on the Unix socket at `path`
/// (`LOCAL_PEERPID` on macOS, `SO_PEERCRED` on Linux); `None` when nothing
/// listens or the OS does not say.
#[cfg(unix)]
pub fn socket_listener_pid(path: &std::path::Path) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let stream = std::os::unix::net::UnixStream::connect(path).ok()?;
    let fd = stream.as_raw_fd();
    #[cfg(target_vendor = "apple")]
    {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: getsockopt into a properly sized pid_t on a live socket.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        (rc == 0 && pid > 0).then_some(pid as u32)
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: getsockopt into a properly sized ucred on a live socket.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        (rc == 0 && cred.pid > 0).then_some(cred.pid as u32)
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    {
        let _ = fd;
        None
    }
}

/// Whether a server accepts connections on the Unix socket at `path`
/// (a missing file or a refused connect is not listening).
#[cfg(unix)]
pub fn socket_listening(path: &std::path::Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

/// Whether something accepts TCP connections at a loopback URL
/// (`http://127.0.0.1:<port>`). Non-loopback URLs are never probed.
pub fn loopback_listening(url: &str) -> bool {
    let Some(addr) = url::Url::parse(url).ok().and_then(|u| {
        let host: std::net::IpAddr = u.host_str()?.trim_matches(['[', ']']).parse().ok()?;
        let port = u.port_or_known_default()?;
        host.is_loopback()
            .then_some(std::net::SocketAddr::new(host, port))
    }) else {
        return false;
    };
    std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(500)).is_ok()
}

/// The discovery file at `path` when its daemon accepts connections.
/// A discovery file whose daemon provably exited ([`Discovery::is_stale`])
/// is removed with its socket; one whose pid is still alive is left alone
/// (a daemon that is starting, or a reused pid) and reported as not
/// running.
pub fn live_discovery(path: &std::path::Path) -> Option<Discovery> {
    let d = Discovery::read(path)?;
    if d.listening() {
        return Some(d);
    }
    remove_stale(path, &d);
    None
}

/// Removes the discovery file at `path` and the socket it records when
/// [`Discovery::is_stale`] holds for `d`, and only when `path` still holds
/// `d` (a daemon that started meanwhile keeps its files). Returns whether
/// it removed the discovery file.
pub fn remove_stale(path: &std::path::Path, d: &Discovery) -> bool {
    if !d.is_stale() {
        return false;
    }
    #[cfg(unix)]
    if let Some(s) = &d.socket_path {
        let s = std::path::Path::new(s);
        // Only a dead socket is removed: never a regular file, a directory
        // or a symlink the discovery file happens to name.
        if is_socket_file(s) && !socket_listening(s) {
            let _ = std::fs::remove_file(s);
        }
    }
    if Discovery::read(path).as_ref() == Some(d) {
        return std::fs::remove_file(path).is_ok();
    }
    false
}

/// Whether `path` itself (not a symlink target) is a Unix socket.
#[cfg(unix)]
pub fn is_socket_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

/// Writes `data` to `path` readable by the owner only (0600 on Unix) from
/// the moment it exists, atomically. For files holding tokens.
pub fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    cua_home::write_private(path, data)
}

/// Sets mode 0600 on unix; no-op elsewhere.
pub fn restrict_permissions(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// A random URL-safe token of 256 bits.
pub fn random_token() -> String {
    use base64::Engine;
    let bytes: [u8; 32] = rand::random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    /// An engine's failed-start error is several KiB (it names every mount),
    /// and travels three times in a status: past what a peer takes in headers
    /// the connection broke and the client said the daemon had stopped.
    #[test]
    fn a_long_error_is_cut_so_it_fits_in_a_status_and_a_short_one_is_not() {
        let long = format!("OCI runtime start failed: {}", "mount ".repeat(4000));
        let st = Error::Runtime(long.clone()).to_status();
        let total = st.message().len() + st.details().len();
        assert!(total < 8 * 1024, "{total} bytes");
        assert!(
            st.message().starts_with("OCI runtime start failed: mount"),
            "{}",
            st.message()
        );
        assert!(st.message().contains("more characters"), "{}", st.message());
        // The decoded error still says what failed.
        let back = Error::from_status(&st);
        assert!(
            back.message().starts_with("OCI runtime start failed"),
            "{}",
            back.message()
        );
        let short = Error::Runtime("disk full".into()).to_status();
        assert_eq!(short.message(), "disk full");
        assert_eq!(
            cap_message("x".repeat(MAX_STATUS_MESSAGE).as_str()).len(),
            MAX_STATUS_MESSAGE
        );
    }

    /// Text that is not plain ASCII grows when a status is encoded (up to
    /// ninefold), and a long list of names travels beside the message: the
    /// headers stay under the 16 KiB a peer accepts whatever is in them.
    #[test]
    fn an_error_fits_in_the_headers_of_a_status_whatever_it_says() {
        let names: Vec<String> = (0..2000).map(|i| format!("local:box-{i}")).collect();
        for text in ["é", "箱", "🦀", "%", "\n", " ", "x"] {
            for e in [
                Error::Runtime(text.repeat(5000)),
                Error::Runtime(text.repeat(MAX_STATUS_MESSAGE)),
                Error::AmbiguousSandbox {
                    message: text.repeat(5000),
                    candidates: names.clone(),
                },
                Error::InvalidPlacement {
                    message: text.repeat(5000),
                    axis: "runtime".into(),
                    valid: names.clone(),
                },
            ] {
                let status = e.to_status();
                let mut headers = http::HeaderMap::new();
                status.add_header(&mut headers).unwrap();
                // As HTTP/2 counts them: 32 bytes more for each.
                let size: usize = headers
                    .iter()
                    .map(|(k, v)| k.as_str().len() + v.len() + 32)
                    .sum();
                assert!(size < 15 * 1024, "{text:?}: {size} bytes");
                let back = Error::from_status(&status);
                assert_eq!(back.reason(), e.reason());
                assert!(back.message().starts_with(&text.repeat(400)), "{back}");
                // Names are left out, never cut in half.
                assert!(back.candidates().iter().all(|c| names.contains(c)));
            }
        }
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn only_a_cua_daemon_command_line_counts() {
        assert!(is_daemon_command(
            "/Applications/Cua Spaces.app/Contents/Resources/native/cua daemon start --foreground --loopback 127.0.0.1:0\n"
        ));
        assert!(is_daemon_command(
            "/usr/local/bin/cua-spaces-cli daemon start --foreground"
        ));
        assert!(is_daemon_command(
            "/usr/local/bin/cua-local daemon start --foreground"
        ));
        assert!(!is_daemon_command("/usr/bin/vim daemon start"));
        assert!(!is_daemon_command(
            "/Applications/Cua Spaces.app/Contents/MacOS/cua daemon stop"
        ));
        assert!(!is_daemon_command(""));
    }

    /// A process that looks like a daemon and ignores SIGTERM, as the
    /// daemon that never exited after `Shutdown` did (#4950); reaped by a
    /// thread so a killed one does not linger as a zombie.
    #[cfg(unix)]
    fn stubborn_daemon(dir: &std::path::Path) -> (u32, std::sync::mpsc::Receiver<()>) {
        use std::os::unix::fs::PermissionsExt;
        let exe = dir.join("cua");
        std::fs::write(&exe, "#!/bin/sh\ntrap '' TERM\nwhile :; do sleep 1; done\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = std::process::Command::new(&exe)
            .args(["daemon", "start", "--foreground"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = tx.send(());
        });
        // Until the shell has set its trap.
        std::thread::sleep(std::time::Duration::from_millis(300));
        (pid, rx)
    }

    #[cfg(unix)]
    #[test]
    fn a_daemon_that_ignores_sigterm_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let (pid, exited) = stubborn_daemon(dir.path());
        assert!(is_daemon_process(pid));
        assert!(terminate_daemon(pid, std::time::Duration::from_secs(2)));
        exited
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the stubborn daemon exited");
    }

    #[cfg(unix)]
    #[test]
    fn terminate_never_signals_another_program() {
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        assert!(!is_daemon_process(other.id()));
        assert!(!terminate_daemon(
            other.id(),
            std::time::Duration::from_millis(100)
        ));
        assert!(other.try_wait().unwrap().is_none(), "left running");
        assert!(!terminate_daemon(
            std::process::id(),
            std::time::Duration::from_millis(100)
        ));
        assert!(!terminate_daemon(0, std::time::Duration::from_millis(10)));
        assert!(!terminate_daemon(1, std::time::Duration::from_millis(10)));
        assert!(!terminate_daemon(
            i32::MAX as u32 + 1,
            std::time::Duration::from_millis(10)
        ));
        assert!(!terminate_daemon(
            u32::MAX,
            std::time::Duration::from_millis(10)
        ));
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn zombie_process_is_not_alive_and_terminate_returns_immediately() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !is_zombie(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(is_zombie(pid), "un-reaped exited child should be a zombie");
        assert!(!pid_alive(pid), "zombie must be treated as exited");
        let started = std::time::Instant::now();
        assert!(terminate_daemon(pid, std::time::Duration::from_secs(5)));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "terminate_daemon must not wait on a zombie ({:?})",
            started.elapsed()
        );
        child.wait().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_listener_of_a_socket_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        assert_eq!(socket_listener_pid(&path), None);
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert_eq!(socket_listener_pid(&path), Some(std::process::id()));
    }

    #[cfg(feature = "spaces")]
    #[test]
    fn a_teleport_refusal_says_teleport_refused_once() {
        let err = Error::from(cua_spaces::Error::TeleportRefused(
            "the approver declined".into(),
        ));
        assert_eq!(err, Error::TeleportRefused("the approver declined".into()));
        assert_eq!(err.to_string(), "teleport refused: the approver declined");
        let back = Error::from_status(&err.to_status());
        assert_eq!(back.to_string(), "teleport refused: the approver declined");
    }

    #[test]
    fn error_roundtrips_through_status() {
        for e in [
            Error::NotFound("sandbox x".into()),
            Error::SpacesdNotAvailable("no driver".into()),
            Error::Unsupported("local".into()),
            Error::ProviderNotConfigured("local".into()),
            Error::Timeout("t".into()),
            Error::InsufficientDisk("needs 3 GiB".into()),
            Error::HostCapacity("this machine has no room".into()),
            Error::AmbiguousSandbox {
                message: "\"box\" names 2 sandboxes; use one of: local:box, cloud:box".into(),
                candidates: vec!["local:box".into(), "cloud:box".into()],
            },
        ] {
            assert_eq!(Error::from_status(&e.to_status()), e);
        }
    }

    #[cfg(feature = "spaces")]
    #[test]
    fn a_full_machine_is_resource_exhausted_not_not_found() {
        let err = Error::from(cua_spaces::Error::Sandbox(
            cua_sandbox_core::Error::Runtime(cua_sandbox_core::RuntimeError::HostCapacity(
                "this machine has no room for a 2-CPU, 4 GiB Space now. fix: delete a Space".into(),
            )),
        ));
        assert!(matches!(err, Error::HostCapacity(_)), "{err:?}");
        let status = err.to_status();
        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert!(matches!(
            Error::from_status(&status),
            Error::HostCapacity(m) if m.contains("no room")
        ));
    }

    /// The relay's two refusals stay apart through the daemon: signed out
    /// or expired is Unauthenticated (sign in again), signed in but not
    /// allowed (a Space shared with you, renamed) is PermissionDenied.
    #[test]
    fn relay_refusals_keep_their_kind_through_the_daemon() {
        let expired = Error::from(cua_spaces::Error::Relay(cua_host::Error::Unauthenticated(
            "Relay authentication failed. Sign in again to refresh your computers.".into(),
        )));
        assert!(matches!(&expired, Error::Unauthenticated(_)), "{expired:?}");
        let status = expired.to_status();
        assert_eq!(status.code(), tonic::Code::Unauthenticated);
        assert!(
            matches!(Error::from_status(&status), Error::Unauthenticated(m) if m.contains("Sign in again"))
        );

        let refused = Error::from(cua_spaces::Error::Relay(cua_host::Error::PermissionDenied(
            "studio is shared with you. Only its owner can rename it.".into(),
        )));
        assert_eq!(
            refused,
            Error::PermissionDenied(
                "studio is shared with you. Only its owner can rename it.".into()
            )
        );
        let status = refused.to_status();
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        assert_eq!(Error::from_status(&status), refused);
        // A plain status (no detail) maps by its code too.
        assert!(matches!(
            Error::from_status(&tonic::Status::permission_denied("no")),
            Error::PermissionDenied(_)
        ));
        // The teleport gate keeps its own kind on the same code.
        let teleport = Error::TeleportRefused("the approver declined".into());
        assert_eq!(Error::from_status(&teleport.to_status()), teleport);
    }

    #[test]
    fn plain_status_maps_by_code() {
        assert!(matches!(
            Error::from_status(&tonic::Status::unauthenticated("no")),
            Error::Unauthenticated(_)
        ));
    }

    #[test]
    fn tokens_are_random_and_long() {
        let (a, b) = (random_token(), random_token());
        assert_ne!(a, b);
        assert!(a.len() >= 43);
    }
}

#[cfg(test)]
mod instance_lock_tests {
    use super::*;
    use std::time::Duration;

    /// One daemon per home: a second one waits for the first, then
    /// refuses naming its pid; once the first is gone the lock is free.
    #[test]
    fn a_second_daemon_for_the_same_home_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("daemon.lock");
        let first = InstanceLock::acquire(&path, Duration::ZERO).unwrap();
        let started = std::time::Instant::now();
        let held = InstanceLock::acquire(&path, Duration::from_millis(300)).unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert_eq!(held.pid, Some(std::process::id()));
        assert!(held.to_string().contains("cua daemon stop"), "{held}");
        drop(first);
        // A child another test spawns in this window holds a copy of the
        // locked descriptor until its exec closes it, so wait like a daemon.
        InstanceLock::acquire(&path, Duration::from_secs(5)).unwrap();
    }

    /// A daemon waiting for the lock gets it when the old one exits within
    /// the wait (an app restarting its daemon).
    #[test]
    fn the_lock_is_taken_once_the_old_daemon_exits() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("daemon.lock");
        let first = InstanceLock::acquire(&path, Duration::ZERO).unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(first);
        });
        InstanceLock::acquire(&path, Duration::from_secs(5)).unwrap();
        t.join().unwrap();
    }

    #[test]
    fn holder_reports_locked_pid_without_creating_a_file() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("daemon.lock");
        assert_eq!(InstanceLock::holder(&path), None);
        assert!(!path.exists());
        let first = InstanceLock::acquire(&path, Duration::ZERO).unwrap();
        let held = InstanceLock::holder(&path).expect("locked");
        assert_eq!(held.pid, Some(std::process::id()));
        drop(first);
        assert_eq!(InstanceLock::holder(&path), None);
    }

    #[cfg(unix)]
    #[test]
    fn unlinking_the_lock_file_marks_the_old_handle_stale_and_reacquires_the_path() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("daemon.lock");
        let first = InstanceLock::acquire(&path, Duration::ZERO).unwrap();
        assert!(first.is_current());
        std::fs::remove_file(&path).unwrap();
        assert!(!first.is_current());
        let second = InstanceLock::acquire(&path, Duration::ZERO).unwrap();
        assert!(second.is_current());
        assert!(!first.is_current());
        // Dropping the unlinked first lock must not release the second lock.
        drop(first);
        assert!(InstanceLock::acquire(&path, Duration::ZERO).is_err());
        drop(second);
    }

    #[test]
    fn dropping_lock_unlocks_even_with_cloned_descriptor_open() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("daemon.lock");
        let first = InstanceLock::acquire(&path, Duration::ZERO).unwrap();
        let cloned = first
            ._file
            .as_ref()
            .expect("lock file")
            .try_clone()
            .unwrap();
        assert_eq!(
            InstanceLock::holder(&path).and_then(|h| h.pid),
            Some(std::process::id())
        );
        // Simulate a duplicated descriptor held across drop by a forked child
        // between fork and exec.
        drop(first);
        assert_eq!(InstanceLock::holder(&path), None);
        let second = InstanceLock::acquire(&path, Duration::ZERO)
            .expect("second acquire should succeed immediately after drop");
        assert!(InstanceLock::holder(&path).is_some());
        drop(second);
        drop(cloned);
    }

    #[test]
    fn dropping_unlocked_fallback_does_not_unlock_shared_descriptor() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("daemon.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        file.try_lock().unwrap();
        let cloned = file.try_clone().unwrap();
        let unlocked = InstanceLock {
            _file: Some(cloned),
            locked: false,
            path: path.clone(),
            #[cfg(unix)]
            id: None,
        };
        drop(unlocked);
        assert!(InstanceLock::holder(&path).is_some());
        let _ = file.unlock();
        drop(file);
    }
}
