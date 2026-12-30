// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Keyvault socket: framing, server and client.
//!
//! - One Unix socket, `$CUA_HOME/keyvault.sock`, mode 0600, bound inside a
//!   private 0700 directory and renamed into place (no chmod race); on
//!   Windows one named pipe standing for that path, open to this account
//!   only ([`crate::winpipe`]). Never TCP, HTTP, gRPC-Web, WebSocket or MCP:
//!   nothing a browser can reach.
//! - Frames: a 4-byte big-endian length, then JSON. At most 1 MiB. One
//!   response per request.
//! - Every connection is identified by the kernel before its first request
//!   ([`crate::caller::identify_peer`], [`crate::winpeer::identify_pipe_peer`]);
//!   a peer that cannot be identified is refused and the refusal is audited.
//! - Clients verify the server the same way (a same-user process could bind
//!   the path first and phish consent).

use std::path::{Path, PathBuf};
#[cfg(any(unix, windows))]
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroize;

use crate::audit::{AuditEntry, Verification};
#[cfg(any(unix, windows))]
use crate::broker::StageSink;
use crate::broker::{
    AccessRequest, ApproveOptions, Broker, Decision, DeliveryOptions, ImportReport, ImportSpec,
    InitRequest, Inventory, ItemPage, LockOutcome, LoginOutcome, LoginRequest, PasswordImportSpec,
    PendingView, RuleSpec, SiteIcon, Status, TeleportOutcome, TeleportRequest, TeleportStage,
    UnlockRequest, VerifyPassphraseRequest,
};
use crate::caller::{CallerIdentity, TrustPolicy};
use crate::model::{Delivery, Grant, ItemPolicy, UnattendedRule, UnlockPolicy};
use crate::{Error, Result};

/// Largest frame accepted either way.
pub const MAX_FRAME: usize = 1024 * 1024;
/// Idle time before the server drops a connection.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a client may take to read one frame.
#[cfg(any(unix, windows))]
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Requests per connection.
pub const MAX_REQUESTS_PER_CONNECTION: usize = 10_000;

/// A request. `op` selects the operation.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Status (any caller).
    Status,
    /// Create the vault.
    Init(InitRequest),
    /// Unlock.
    Unlock(UnlockRequest),
    /// Check the passphrase, locked or unlocked, changing nothing.
    VerifyPassphrase(VerifyPassphraseRequest),
    /// Lock.
    Lock,
    /// The kill switch.
    SetDisabled {
        /// On (true) or off.
        disabled: bool,
    },
    /// Auto-wipe of delivered copies (off: they stay until wiped).
    SetAutoWipe {
        /// On (true) or off.
        on: bool,
    },
    /// Unlock policy.
    SetUnlockPolicy {
        /// Policy.
        policy: UnlockPolicy,
        /// Idle minutes.
        #[serde(default)]
        auto_lock_minutes: Option<u32>,
    },
    /// One page of items. Names (domains and keys) only inside the browse
    /// window; outside it: app, type, lock state and times.
    ListItems {
        /// Items to skip.
        #[serde(default)]
        offset: usize,
        /// Page size (default and most: [`crate::broker::MAX_PAGE`]).
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Site icons (empty while the browse window is closed).
    ListFavicons,
    /// Open the browse window (needs presence): item names become visible
    /// for a few minutes.
    Browse,
    /// Close the browse window.
    EndBrowse,
    /// A host app's per-site inventory.
    Inventory {
        /// Provider id.
        app: String,
        /// Profile.
        #[serde(default)]
        profile: Option<String>,
    },
    /// Whether a teleport of a host app can work now (OS permissions and
    /// profiles; reads no secret, asks for no presence).
    Readiness {
        /// Provider id.
        app: String,
        /// Profile to check; the last used one when omitted.
        #[serde(default)]
        profile: Option<String>,
    },
    /// Import into the vault.
    Import(ImportSpec),
    /// Import a browser's saved passwords (sealed; used only to sign in).
    ImportPasswords(PasswordImportSpec),
    /// Sign in to a site in a target Space with a saved password.
    Login(LoginRequest),
    /// Delete items, wiping every live copy of them in Spaces.
    DeleteItems {
        /// Item ids.
        ids: Vec<String>,
    },
    /// Lock or unlock items together. Unlocking allows unattended access
    /// and asks for presence once for the batch.
    SetLocked {
        /// Item ids.
        ids: Vec<String>,
        /// Lock (true) or unlock.
        locked: bool,
    },
    /// "Never ask again" on the unlock prompt.
    SetSkipUnlockPrompt {
        /// On (true) or off.
        on: bool,
    },
    /// Set an item's policy.
    SetItemPolicy {
        /// Item id.
        id: String,
        /// Policy.
        policy: ItemPolicy,
    },
    /// Ask for access (any caller).
    RequestAccess(AccessRequest),
    /// Wait for the answer (the requester only).
    AwaitDecision {
        /// Request id.
        request_id: String,
        /// Wait bound (max 120 s).
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Pending requests.
    ListPending,
    /// Approve.
    Approve {
        /// Request id.
        request_id: String,
        /// Narrowing.
        #[serde(default)]
        options: ApproveOptions,
    },
    /// Deny.
    Deny {
        /// Request id.
        request_id: String,
    },
    /// Grants.
    ListGrants,
    /// Revoke a grant (`*`: all).
    RevokeGrant {
        /// Grant id.
        id: String,
    },
    /// Rules.
    ListRules,
    /// Add a rule.
    AddRule(RuleSpec),
    /// Remove a rule.
    RemoveRule {
        /// Rule id.
        id: String,
    },
    /// Teleport items to a target.
    Teleport {
        /// What to deliver, and where.
        #[serde(flatten)]
        request: TeleportRequest,
        /// The user's choices. Older clients never sent any: the strict
        /// ones. An older daemon ignores them, which is as strict.
        #[serde(default)]
        options: DeliveryOptions,
    },
    /// Import and immediately teleport, as one call with one presence
    /// confirmation (`Broker::import_and_teleport`): what a direct
    /// (non-MCP) teleport uses instead of exporting and uploading on its
    /// own.
    ImportAndTeleport {
        /// What to capture.
        spec: ImportSpec,
        /// Target Space.
        target: String,
        /// Keep the captured item(s) in the vault afterward.
        #[serde(default)]
        save: bool,
        /// Stream [`TeleportStage`] frames (`Response::stage`) before the
        /// reply. Off for older clients, which read one reply per request.
        #[serde(default)]
        progress: bool,
        /// Open the app in the Space after importing it. On unless a client
        /// says otherwise (older clients never sent it).
        #[serde(default = "default_true")]
        launch: bool,
        /// The user's choices, as in [`Request::Teleport`].
        #[serde(default)]
        options: DeliveryOptions,
    },
    /// Wipe deliveries on a target.
    Release {
        /// Target.
        target: String,
    },
    /// Deliveries.
    ListDeliveries,
    /// Audit tail.
    Audit {
        /// Entries.
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Verify the audit chain.
    VerifyAudit,
}

/// Error codes on the wire.
pub fn error_code(e: &Error) -> &'static str {
    match e {
        Error::Locked => "locked",
        Error::NoVault(_) => "no_vault",
        Error::Disabled => "disabled",
        Error::Forbidden(_) => "forbidden",
        Error::PresenceFailed(_) => "presence_failed",
        Error::Denied(_) => "denied",
        Error::Capability(m) if m.contains("replay") => "replay",
        Error::Capability(m) if m.contains("expired") => "expired",
        Error::Capability(_) => "forbidden",
        Error::NotFound(_) => "not_found",
        Error::Invalid(_) | Error::WrongCredential => "invalid",
        Error::Unsupported(_) => "unsupported",
        Error::RateLimited(_) => "rate_limited",
        Error::HostEffectsRefused(_) => "host_effects_refused",
        _ => "internal",
    }
}

/// A wire error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireError {
    /// Code (see [`error_code`]).
    pub code: String,
    /// Message (never contains secrets).
    pub message: String,
}

/// A response frame.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    /// Success.
    pub ok: bool,
    /// Result (when `ok`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Error (when not `ok`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
    /// A progress frame before the reply (only to a request that asked
    /// for them); the reply itself never has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<TeleportStage>,
}

impl Response {
    fn ok(v: impl Serialize) -> Self {
        Self {
            ok: true,
            result: Some(serde_json::to_value(v).unwrap_or(Value::Null)),
            error: None,
            stage: None,
        }
    }

    fn err(e: &Error) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(WireError {
                code: error_code(e).into(),
                message: e.to_string(),
            }),
            stage: None,
        }
    }

    // Stage frames stream over the socket and the pipe.
    #[cfg(any(unix, windows))]
    fn stage(s: TeleportStage) -> Self {
        Self {
            ok: true,
            result: None,
            error: None,
            stage: Some(s),
        }
    }
}

/// Most stage frames one request streams (each upload chunk is one).
pub const MAX_STAGE_FRAMES: usize = 100_000;

async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame of {n} bytes exceeds {MAX_FRAME}"),
        ));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

async fn write_frame<W: AsyncWriteExt + Unpin>(w: &mut W, bytes: &[u8]) -> std::io::Result<()> {
    if bytes.len() > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "response too large",
        ));
    }
    w.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    w.write_all(bytes).await?;
    w.flush().await
}

/// [`write_frame`] to a client, which gets [`WRITE_TIMEOUT`] to take it: one
/// that stopped reading (a suspended process) counts as gone.
#[cfg(any(unix, windows))]
async fn write_reply<W: AsyncWriteExt + Unpin>(w: &mut W, bytes: &[u8]) -> std::io::Result<()> {
    tokio::time::timeout(WRITE_TIMEOUT, write_frame(w, bytes)).await?
}

/// Dispatches one request for a verified caller.
pub async fn dispatch(broker: &Broker, caller: &CallerIdentity, req: Request) -> Response {
    macro_rules! reply {
        ($e:expr) => {
            match $e {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(&e),
            }
        };
    }
    match req {
        Request::Status => Response::ok(broker.status(caller).await),
        Request::Init(r) => reply!(
            broker
                .init(caller, r)
                .await
                .map(|k| serde_json::json!({ "recovery_key": k }))
        ),
        Request::Unlock(r) => reply!(broker.unlock(caller, r).await),
        Request::VerifyPassphrase(r) => reply!(broker.verify_passphrase(caller, r).await),
        Request::Lock => reply!(broker.lock(caller).await),
        Request::SetDisabled { disabled } => reply!(broker.set_disabled(caller, disabled).await),
        Request::SetAutoWipe { on } => reply!(broker.set_auto_wipe(caller, on).await),
        Request::SetUnlockPolicy {
            policy,
            auto_lock_minutes,
        } => reply!(
            broker
                .set_unlock_policy(caller, policy, auto_lock_minutes)
                .await
        ),
        Request::ListItems { offset, limit } => reply!(
            broker
                .list_items(caller, offset, limit.unwrap_or(crate::broker::MAX_PAGE))
                .await
        ),
        Request::ListFavicons => reply!(broker.list_favicons(caller).await),
        Request::Browse => reply!(
            broker
                .browse(caller)
                .await
                .map(|until| serde_json::json!({ "browse_until_ms": until }))
        ),
        Request::EndBrowse => reply!(broker.end_browse(caller).await),
        Request::Inventory { app, profile } => {
            reply!(broker.inventory(caller, &app, profile.as_deref()).await)
        }
        Request::Readiness { app, profile } => {
            reply!(broker.readiness(caller, &app, profile.as_deref()).await)
        }
        Request::Import(spec) => reply!(broker.import(caller, spec).await),
        Request::ImportPasswords(spec) => reply!(broker.import_passwords(caller, spec).await),
        Request::Login(r) => reply!(broker.login(caller, r).await),
        Request::DeleteItems { ids } => reply!(broker.delete_items(caller, ids).await),
        Request::SetLocked { ids, locked } => reply!(broker.set_locked(caller, ids, locked).await),
        Request::SetSkipUnlockPrompt { on } => {
            reply!(broker.set_skip_unlock_prompt(caller, on).await)
        }
        Request::SetItemPolicy { id, policy } => {
            reply!(broker.set_item_policy(caller, &id, policy).await)
        }
        Request::RequestAccess(r) => reply!(broker.request_access(caller, r).await),
        Request::AwaitDecision {
            request_id,
            timeout_ms,
        } => reply!(
            broker
                .await_decision(
                    caller,
                    &request_id,
                    Duration::from_millis(timeout_ms.unwrap_or(0).min(120_000))
                )
                .await
        ),
        Request::ListPending => reply!(broker.list_pending(caller).await),
        Request::Approve {
            request_id,
            options,
        } => reply!(broker.approve(caller, &request_id, options).await),
        Request::Deny { request_id } => reply!(broker.deny(caller, &request_id).await),
        Request::ListGrants => reply!(broker.list_grants(caller).await),
        Request::RevokeGrant { id } => reply!(broker.revoke_grant(caller, &id).await),
        Request::ListRules => reply!(broker.list_rules(caller).await),
        Request::AddRule(spec) => reply!(broker.add_rule(caller, spec).await),
        Request::RemoveRule { id } => reply!(broker.remove_rule(caller, &id).await),
        Request::Teleport { request, options } => {
            reply!(broker.teleport_with_options(caller, request, options).await)
        }
        Request::ImportAndTeleport {
            spec,
            target,
            save,
            launch,
            options,
            progress: _,
        } => {
            reply!(
                broker
                    .import_and_teleport_with_options(
                        caller, spec, target, save, launch, options, None
                    )
                    .await
            )
        }
        Request::Release { target } => reply!(broker.release(caller, &target).await),
        Request::ListDeliveries => reply!(broker.list_deliveries(caller).await),
        Request::Audit { limit } => reply!(broker.audit_tail(caller, limit.unwrap_or(200)).await),
        Request::VerifyAudit => reply!(
            broker
                .verify_audit(caller)
                .await
                .map(VerificationView::from)
        ),
    }
}

/// Serializable audit verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationView {
    /// Intact.
    pub ok: bool,
    /// Entries.
    pub entries: u64,
    /// Entries written while locked (not MAC'd).
    pub unauthenticated: u64,
    /// First bad line.
    #[serde(default)]
    pub tampered_line: Option<u64>,
    /// Why.
    #[serde(default)]
    pub reason: Option<String>,
}

impl From<Verification> for VerificationView {
    fn from(v: Verification) -> Self {
        Self {
            ok: v.ok(),
            entries: v.entries,
            unauthenticated: v.unauthenticated,
            tampered_line: v.tamper.as_ref().map(|t| t.line),
            reason: v.tamper.map(|t| t.reason),
        }
    }
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

#[cfg(unix)]
const ALREADY_LISTENING_PREFIX: &str = "another Keyvault is already listening at ";

/// Maximum Unix domain socket path length in bytes (excluding the trailing
/// NUL terminator in `sockaddr_un.sun_path`: 103 on macOS, 107 on Linux).
#[cfg(unix)]
pub const MAX_UNIX_SOCKET_PATH: usize = {
    // SAFETY: `sockaddr_un` is a plain C struct; only the fixed length of
    // `sun_path` is read.
    let addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_path.len() - 1
};

/// Length of a staging directory name (`.k` plus 8 unpadded base64url chars
/// encoding 6 CSPRNG bytes).
#[cfg(unix)]
const STAGING_NAME_LEN: usize = 10;

/// Byte length of the full staging suffix `/.k<8>/s` appended to the parent
/// directory (13 bytes, strictly shorter than `"/keyvault.sock"` at 14 bytes).
#[cfg(unix)]
const STAGING_SUFFIX_LEN: usize = 1 + STAGING_NAME_LEN + 2;

/// Returns `true` when `err` came from [`bind`] rejecting a path with a live
/// listener already answering on it.
#[cfg(unix)]
pub fn is_busy_error(err: &Error) -> bool {
    matches!(err, Error::Invalid(msg) if msg.starts_with(ALREADY_LISTENING_PREFIX))
}

#[cfg(unix)]
fn retry_eintr(mut f: impl FnMut() -> libc::c_int) -> std::io::Result<libc::c_int> {
    loop {
        let rc = f();
        if rc >= 0 {
            return Ok(rc);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(unix)]
fn verify_private_dir_fd(fd: libc::c_int, label: &Path) -> Result<()> {
    // SAFETY: `libc::stat` is a plain C struct initialized by `fstat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    retry_eintr(|| {
        // SAFETY: `fd` is a valid open descriptor and `st` is writable.
        unsafe { libc::fstat(fd, &mut st) }
    })?;
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(Error::Forbidden(format!(
            "{} is not a real directory (a symlink or file could redirect the socket)",
            label.display()
        )));
    }
    // SAFETY: `getuid` has no preconditions.
    let ours = unsafe { libc::getuid() };
    if st.st_uid != ours {
        return Err(Error::Forbidden(format!(
            "{} is owned by uid {}, not this user; refusing",
            label.display(),
            st.st_uid
        )));
    }
    let mode = st.st_mode & 0o777;
    if mode & 0o077 != 0 {
        return Err(Error::Forbidden(format!(
            "{} is reachable by other users (mode {mode:o}); the Keyvault socket must live in a 0700 dir",
            label.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn open_validated_dir(dir: &Path) -> Result<std::os::fd::OwnedFd> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| Error::Invalid(format!("socket path contains NUL: {}", dir.display())))?;
    let raw = retry_eintr(|| {
        // SAFETY: `c_path` is a valid NUL-terminated string; no extra varargs
        // are read because `O_CREAT` is not set.
        unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        }
    })
    .map_err(|e| match e.raw_os_error() {
        Some(libc::ELOOP) | Some(libc::ENOTDIR) => Error::Forbidden(format!(
            "{} is not a real directory (a symlink or file could redirect the socket)",
            dir.display()
        )),
        _ => Error::Io(e),
    })?;
    // SAFETY: `raw` is a newly opened owned file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    verify_private_dir_fd(fd.as_raw_fd(), dir)?;
    Ok(fd)
}

#[cfg(unix)]
struct StagingDir<'a> {
    parent_fd: std::os::fd::BorrowedFd<'a>,
    name: std::ffi::CString,
    name_str: String,
    fd: Option<std::os::fd::OwnedFd>,
    moved: bool,
}

#[cfg(unix)]
impl Drop for StagingDir<'_> {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;

        if let Some(fd) = self.fd.take() {
            if !self.moved {
                let _ = retry_eintr(|| {
                    // SAFETY: `fd` is an open directory fd and `c"s"` is NUL-terminated.
                    unsafe { libc::unlinkat(fd.as_raw_fd(), c"s".as_ptr(), 0) }
                });
            }
            drop(fd);
        }
        let _ = retry_eintr(|| {
            // SAFETY: `parent_fd` outlives `self` and `self.name` is NUL-terminated.
            unsafe {
                libc::unlinkat(
                    self.parent_fd.as_raw_fd(),
                    self.name.as_ptr(),
                    libc::AT_REMOVEDIR,
                )
            }
        });
    }
}

#[cfg(unix)]
fn create_staging_dir<'a>(
    parent_fd: std::os::fd::BorrowedFd<'a>,
    parent: &Path,
) -> Result<StagingDir<'a>> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let mut last_err = None;
    for _ in 0..16 {
        // 6 CSPRNG bytes (8 unpadded base64url chars, 48 bits) keep the staging
        // suffix at 13 bytes (`/.k<8>/s`), shorter than `"/keyvault.sock"` (14),
        // while `mkdirat` enforces exclusive creation inside the already-private
        // 0700 parent.
        let raw_id = crate::crypto::random_bytes::<6>()?;
        let name_str = format!(".k{}", crate::crypto::b64url_encode(&raw_id));
        debug_assert_eq!(name_str.len(), STAGING_NAME_LEN);
        let name = CString::new(name_str.as_str())
            .expect("ASCII base64url staging directory name never contains NUL");
        match retry_eintr(|| {
            // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
            unsafe { libc::mkdirat(parent_fd.as_raw_fd(), name.as_ptr(), 0o700) }
        }) {
            Ok(_) => {
                // Arm cleanup immediately so the directory is removed if open,
                // fstat, or fchmod fails.
                let mut guard = StagingDir {
                    parent_fd,
                    name,
                    name_str,
                    fd: None,
                    moved: false,
                };
                let raw = retry_eintr(|| {
                    // SAFETY: `parent_fd` is a valid directory fd and `guard.name` is NUL-terminated.
                    unsafe {
                        libc::openat(
                            parent_fd.as_raw_fd(),
                            guard.name.as_ptr(),
                            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        )
                    }
                })?;
                // SAFETY: `raw` is a newly opened owned file descriptor.
                let fd = unsafe { OwnedFd::from_raw_fd(raw) };
                let staging_path = parent.join(&guard.name_str);
                verify_private_dir_fd(fd.as_raw_fd(), &staging_path)?;
                // Guard against restrictive umasks (e.g. 0177) clearing owner bits.
                retry_eintr(|| {
                    // SAFETY: `fd` is a valid open directory fd we just created.
                    unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) }
                })?;
                guard.fd = Some(fd);
                return Ok(guard);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Io(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique keyvault staging directory",
        )
    })))
}

#[cfg(unix)]
fn unlink_if_exists(dir_fd: std::os::fd::BorrowedFd<'_>, name: &std::ffi::CStr) -> Result<()> {
    use std::os::fd::AsRawFd;

    match retry_eintr(|| {
        // SAFETY: `dir_fd` is an open directory fd and `name` is NUL-terminated.
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), 0) }
    }) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Binds `s` inside a fresh 0700 staging directory under `parent_fd`, applies
/// `fchmodat(0600)`, and renames it to `file_name_c`. Returns `Ok(None)` when
/// the staging path exceeds `MAX_UNIX_SOCKET_PATH` and `/proc/self/fd` binding
/// is unavailable so the caller can fall back to direct binding.
#[cfg(unix)]
fn bind_staged(
    parent_fd: std::os::fd::BorrowedFd<'_>,
    parent: &Path,
    file_name_c: &std::ffi::CStr,
) -> Result<Option<tokio::net::UnixListener>> {
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::ffi::OsStrExt;

    let mut staging = create_staging_dir(parent_fd, parent)?;
    let staging_fd = staging
        .fd
        .as_ref()
        .expect("created staging dir holds fd")
        .as_fd();
    let tmp = parent.join(&staging.name_str).join("s");
    let listener = if tmp.as_os_str().as_bytes().len() <= MAX_UNIX_SOCKET_PATH {
        tokio::net::UnixListener::bind(&tmp)?
    } else {
        #[cfg(target_os = "linux")]
        {
            let proc_path = format!("/proc/self/fd/{}/s", staging_fd.as_raw_fd());
            match std::os::unix::net::UnixListener::bind(&proc_path) {
                Ok(std_listener) => {
                    std_listener.set_nonblocking(true)?;
                    tokio::net::UnixListener::from_std(std_listener)?
                }
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENOTDIR)) => {
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            return Ok(None);
        }
    };
    retry_eintr(|| {
        // SAFETY: `staging_fd` is an open directory fd and `c"s"` is NUL-terminated.
        unsafe { libc::fchmodat(staging_fd.as_raw_fd(), c"s".as_ptr(), 0o600, 0) }
    })?;
    retry_eintr(|| {
        // SAFETY: `staging_fd` and `parent_fd` are open directory fds and both
        // entry names are NUL-terminated.
        unsafe {
            libc::renameat(
                staging_fd.as_raw_fd(),
                c"s".as_ptr(),
                parent_fd.as_raw_fd(),
                file_name_c.as_ptr(),
            )
        }
    })?;
    staging.moved = true;
    drop(staging);
    Ok(Some(listener))
}

/// Binds `path` directly inside an already-validated 0700 directory owned by
/// this user. Used only when a custom filename is shorter than the 13-byte
/// `/.k<8>/s` staging suffix and the staging path exceeds `MAX_UNIX_SOCKET_PATH`
/// while `path` fits (on non-Linux Unix, or Linux without `/proc/self/fd`).
#[cfg(unix)]
fn bind_direct_in_private_dir(
    parent_fd: std::os::fd::BorrowedFd<'_>,
    path: &Path,
    file_name_c: &std::ffi::CStr,
) -> Result<tokio::net::UnixListener> {
    use std::os::fd::AsRawFd;

    struct UnlinkOnDrop<'a> {
        parent_fd: std::os::fd::BorrowedFd<'a>,
        name: &'a std::ffi::CStr,
        armed: bool,
    }
    impl Drop for UnlinkOnDrop<'_> {
        fn drop(&mut self) {
            if self.armed {
                let _ = retry_eintr(|| {
                    // SAFETY: `parent_fd` outlives `self` and `self.name` is NUL-terminated.
                    unsafe { libc::unlinkat(self.parent_fd.as_raw_fd(), self.name.as_ptr(), 0) }
                });
            }
        }
    }

    unlink_if_exists(parent_fd, file_name_c)?;
    let std_listener = std::os::unix::net::UnixListener::bind(path)?;
    let mut cleanup = UnlinkOnDrop {
        parent_fd,
        name: file_name_c,
        armed: true,
    };
    retry_eintr(|| {
        // SAFETY: `parent_fd` is an open directory fd and `file_name_c` is NUL-terminated.
        unsafe { libc::fchmodat(parent_fd.as_raw_fd(), file_name_c.as_ptr(), 0o600, 0) }
    })?;
    std_listener.set_nonblocking(true)?;
    let listener = tokio::net::UnixListener::from_std(std_listener)?;
    cleanup.armed = false;
    Ok(listener)
}

/// Binds the keyvault socket at `path`: inside a private 0700 staging directory
/// first, then chmodded to 0600 and renamed into place so it is never reachable
/// with looser modes. For custom socket filenames shorter than the 13-byte
/// `/.k<8>/s` staging suffix whose staging path exceeds `MAX_UNIX_SOCKET_PATH`,
/// Linux binds via `/proc/self/fd/<fd>/s` and other Unix platforms (or Linux
/// without `/proc`) bind directly inside the validated 0700 parent and
/// immediately chmod to 0600. Refuses when a live server already answers there.
#[cfg(unix)]
pub async fn bind(path: &Path) -> Result<tokio::net::UnixListener> {
    use std::ffi::CString;
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStrExt;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| Error::Invalid("socket path has no parent".into()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| Error::Invalid("socket path has no file name".into()))?;
    let path_len = path.as_os_str().as_bytes().len();
    if path_len > MAX_UNIX_SOCKET_PATH {
        return Err(Error::Invalid(format!(
            "socket path is {path_len} bytes, exceeding the {MAX_UNIX_SOCKET_PATH}-byte Unix socket limit: {}",
            path.display()
        )));
    }
    let file_name_c = CString::new(file_name.as_bytes())
        .map_err(|_| Error::Invalid(format!("socket path contains NUL: {}", path.display())))?;
    // Reject a symlink or non-directory parent before `private_dir` can call
    // `set_permissions(0700)` on a symlink target.
    if let Ok(meta) = std::fs::symlink_metadata(parent)
        && !meta.file_type().is_dir()
    {
        return Err(Error::Forbidden(format!(
            "{} is not a real directory (a symlink or file could redirect the socket)",
            parent.display()
        )));
    }
    crate::store::private_dir(parent)?;
    // The socket must live in a 0700 directory this user owns, so no other user
    // (and no attacker via a redirected $CUA_HOME) can reach or replace it
    // (red-team F16). `open_validated_dir` enforces `O_DIRECTORY | O_NOFOLLOW`,
    // ownership, and 0700 mode on the opened descriptor before probing or unlinking.
    let parent_fd = open_validated_dir(parent)?;
    if std::fs::symlink_metadata(path).is_ok() {
        // `WouldBlock` on a non-blocking Unix connect indicates a full listen
        // backlog on a live (possibly stopped) listener, never a stale socket.
        match tokio::net::UnixStream::connect(path).await {
            Err(e) if cua_home::is_stale_socket(path, &e) => {
                unlink_if_exists(parent_fd.as_fd(), file_name_c.as_c_str())?;
            }
            Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => return Err(e.into()),
            _ => {
                return Err(Error::Invalid(format!(
                    "{ALREADY_LISTENING_PREFIX}{}",
                    path.display()
                )));
            }
        }
    }
    let try_staged = cfg!(target_os = "linux")
        || parent
            .as_os_str()
            .as_bytes()
            .len()
            .saturating_add(STAGING_SUFFIX_LEN)
            <= MAX_UNIX_SOCKET_PATH;
    if try_staged
        && let Some(listener) = bind_staged(parent_fd.as_fd(), parent, file_name_c.as_c_str())?
    {
        return Ok(listener);
    }
    bind_direct_in_private_dir(parent_fd.as_fd(), path, file_name_c.as_c_str())
}

/// Serves until the listener fails. Each connection runs in its own task.
#[cfg(unix)]
pub async fn serve(listener: tokio::net::UnixListener, broker: Arc<Broker>, policy: TrustPolicy) {
    let policy = Arc::new(policy);
    // Bounded by the process lifetime; each iteration handles one accept.
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "keyvault accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let broker = broker.clone();
        let policy = policy.clone();
        tokio::spawn(async move {
            handle(stream, broker, &policy).await;
        });
    }
}

/// Maximum total time allowed to acquire a verification slot and complete
/// peer identification (kernel and bundle checks on Unix, the Authenticode
/// check on Windows). Generous enough to hash a ~230 MiB Linux AppImage bundle
/// on a slow disk while preventing indefinite hangs from an executable on a
/// file system that stalls (a same-UID FUSE server, a dead network share).
#[cfg(any(unix, windows))]
const PEER_VERIFY_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum number of concurrent blocking peer verifications. Keeping the
/// semaphore permit inside `spawn_blocking` until the syscall returns ensures
/// a stalling file system can never exhaust Tokio's blocking thread pool.
#[cfg(any(unix, windows))]
const MAX_CONCURRENT_PEER_VERIFICATIONS: usize = 4;

#[cfg(any(unix, windows))]
fn peer_verify_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| {
        Arc::new(tokio::sync::Semaphore::new(
            MAX_CONCURRENT_PEER_VERIFICATIONS,
        ))
    })
}

#[cfg(any(unix, windows))]
async fn run_peer_verify<F>(
    sem: Arc<tokio::sync::Semaphore>,
    verify_timeout: Duration,
    f: F,
) -> std::result::Result<CallerIdentity, crate::caller::PeerError>
where
    F: FnOnce() -> std::result::Result<CallerIdentity, crate::caller::PeerError> + Send + 'static,
{
    let deadline = tokio::time::Instant::now() + verify_timeout;
    let permit = tokio::time::timeout_at(deadline, sem.acquire_owned())
        .await
        .map_err(|_| {
            crate::caller::PeerError::Unavailable(
                "peer verification timed out waiting for a concurrency slot".into(),
            )
        })?
        .map_err(|_| {
            crate::caller::PeerError::Unavailable("peer verification semaphore closed".into())
        })?;
    let task = tokio::task::spawn_blocking(move || {
        // Hold the permit for the full blocking call, even if the caller times
        // out and drops `JoinHandle`, so stalled threads stay counted.
        let _permit = permit;
        f()
    });
    tokio::time::timeout_at(deadline, task)
        .await
        .map_err(|_| crate::caller::PeerError::Unavailable("peer verification timed out".into()))?
        .map_err(|e| {
            crate::caller::PeerError::Unavailable(format!("peer verification task failed: {e}"))
        })?
}

#[cfg(unix)]
async fn identify_peer_async(
    stream: &tokio::net::UnixStream,
    policy: TrustPolicy,
) -> std::result::Result<CallerIdentity, crate::caller::PeerError> {
    use std::os::fd::{AsFd, AsRawFd};
    // Duplicate the socket fd so that even if `verify_timeout` fires and the
    // caller drops `stream`, the blocking thread cannot inspect a closed or
    // reused file descriptor.
    let owned_fd = stream
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| crate::caller::PeerError::Unavailable(e.to_string()))?;
    run_peer_verify(
        peer_verify_semaphore().clone(),
        PEER_VERIFY_TIMEOUT,
        move || crate::caller::identify_peer(owned_fd.as_raw_fd(), &policy),
    )
    .await
}

#[cfg(unix)]
async fn handle(mut stream: tokio::net::UnixStream, broker: Arc<Broker>, policy: &TrustPolicy) {
    match identify_peer_async(&stream, policy.clone()).await {
        Ok(caller) => serve_connection(stream, caller, broker).await,
        Err(e) => refuse(&mut stream, &broker, e).await,
    }
}

/// The Keyvault's pipe on Windows: the instance waiting for the next client.
#[cfg(windows)]
pub struct PipeListener {
    name: String,
    next: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
}

/// Creates the Keyvault pipe for the socket path `path` (see
/// [`crate::winpipe`]). Refuses when another server already holds it.
#[cfg(windows)]
pub fn bind_pipe(path: &Path) -> Result<PipeListener> {
    let name = crate::winpipe::pipe_name(path);
    let first = crate::winpipe::create_server(&name, true)?;
    Ok(PipeListener {
        name,
        next: Some(first),
    })
}

/// Serves until the process ends. Each connection runs in its own task, and a
/// fresh instance is waiting before a connection is served.
#[cfg(windows)]
pub async fn serve_pipe(mut listener: PipeListener, broker: Arc<Broker>, policy: TrustPolicy) {
    let policy = Arc::new(policy);
    // Bounded by the process lifetime; each iteration handles one accept.
    loop {
        let server = match listener.next.take() {
            Some(s) => s,
            None => match crate::winpipe::create_server(&listener.name, false) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(error = %e, "keyvault pipe instance failed");
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
            },
        };
        if let Err(e) = server.connect().await {
            tracing::warn!(error = %e, "keyvault accept failed");
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        listener.next = crate::winpipe::create_server(&listener.name, false)
            .map_err(|e| tracing::warn!(error = %e, "keyvault pipe instance failed"))
            .ok();
        let broker = broker.clone();
        let policy = policy.clone();
        tokio::spawn(async move {
            handle_pipe(server, broker, &policy).await;
        });
    }
}

/// [`crate::winpeer::identify_pipe_peer`], bounded like the Unix check: it
/// opens and hashes the peer's executable, which may take arbitrarily long.
#[cfg(windows)]
async fn identify_pipe_peer_async(
    pipe: &impl std::os::windows::io::AsHandle,
    policy: TrustPolicy,
    side: crate::winpeer::PipeSide,
) -> std::result::Result<CallerIdentity, crate::caller::PeerError> {
    use std::os::windows::io::AsRawHandle;
    // Duplicate the pipe handle so that even if the check times out and the
    // caller drops `pipe`, the blocking thread cannot inspect a closed or
    // reused handle.
    let owned = pipe
        .as_handle()
        .try_clone_to_owned()
        .map_err(|e| crate::caller::PeerError::Unavailable(e.to_string()))?;
    run_peer_verify(
        peer_verify_semaphore().clone(),
        PEER_VERIFY_TIMEOUT,
        move || crate::winpeer::identify_pipe_peer(owned.as_raw_handle(), &policy, side),
    )
    .await
}

#[cfg(windows)]
async fn handle_pipe(
    mut pipe: tokio::net::windows::named_pipe::NamedPipeServer,
    broker: Arc<Broker>,
    policy: &TrustPolicy,
) {
    match identify_pipe_peer_async(&pipe, policy.clone(), crate::winpeer::PipeSide::Client).await {
        Ok(caller) => serve_connection(pipe, caller, broker).await,
        Err(e) => refuse(&mut pipe, &broker, e).await,
    }
}

/// A peer that could not be identified is refused, and the refusal audited.
#[cfg(any(unix, windows))]
async fn refuse<S: AsyncWriteExt + Unpin>(
    stream: &mut S,
    broker: &Broker,
    e: crate::caller::PeerError,
) {
    broker.record_rejected(&e.to_string()).await;
    let resp = Response::err(&Error::Forbidden(format!("caller not identified: {e}")));
    if let Ok(b) = serde_json::to_vec(&resp) {
        let _ = write_frame(stream, &b).await;
    }
}

/// A reply as frame bytes. One over [`MAX_FRAME`] becomes an error the client
/// can show, instead of a connection that closes without an answer.
#[cfg(any(unix, windows))]
fn encode_reply(resp: &Response) -> serde_json::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(resp)?;
    if bytes.len() <= MAX_FRAME {
        return Ok(bytes);
    }
    let n = bytes.len();
    bytes.zeroize();
    serde_json::to_vec(&Response::err(&Error::Invalid(format!(
        "the answer is {n} bytes; the limit is {MAX_FRAME}. Ask for fewer entries"
    ))))
}

/// Answers one identified peer's requests until it goes away.
#[cfg(any(unix, windows))]
async fn serve_connection<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    mut stream: S,
    caller: CallerIdentity,
    broker: Arc<Broker>,
) {
    broker.remember_caller(&caller).await;
    for _ in 0..MAX_REQUESTS_PER_CONNECTION {
        let mut frame = match tokio::time::timeout(IDLE_TIMEOUT, read_frame(&mut stream)).await {
            Ok(Ok(Some(f))) => f,
            _ => return,
        };
        let parsed = serde_json::from_slice::<Request>(&frame);
        // `init`, `unlock` and `verify_passphrase` frames carry a passphrase:
        // wipe the raw bytes as soon as they are parsed.
        frame.zeroize();
        let resp = match parsed {
            Ok(Request::ImportAndTeleport {
                spec,
                target,
                save,
                progress: true,
                launch,
                options,
            }) => {
                match teleport_streaming(
                    &mut stream,
                    &broker,
                    &caller,
                    spec,
                    target,
                    save,
                    launch,
                    options,
                )
                .await
                {
                    Some(r) => r,
                    None => return,
                }
            }
            Ok(req) => dispatch(&broker, &caller, req).await,
            Err(e) => Response::err(&Error::Invalid(format!("bad request: {e}"))),
        };
        let Ok(mut bytes) = encode_reply(&resp) else {
            return;
        };
        drop(resp);
        // An `init` reply carries the recovery key.
        let written = write_reply(&mut stream, &bytes).await;
        bytes.zeroize();
        if written.is_err() {
            return;
        }
    }
}

/// `import_and_teleport` with its stages written as frames while it runs;
/// the reply is returned for the caller to write. None when the client went
/// away (the teleport still finishes). The teleport never waits for the
/// client to read: it takes the broker's locks, so leaving it half polled
/// could stop every other caller too.
#[cfg(any(unix, windows))]
#[allow(clippy::too_many_arguments)]
async fn teleport_streaming<S: AsyncWriteExt + Unpin>(
    stream: &mut S,
    broker: &Broker,
    caller: &CallerIdentity,
    spec: ImportSpec,
    target: String,
    save: bool,
    launch: bool,
    options: DeliveryOptions,
) -> Option<Response> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<TeleportStage>();
    let sink: StageSink = Arc::new(move |s| {
        let _ = tx.send(s);
    });
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
    let work = async move {
        let result = broker
            .import_and_teleport_with_options(
                caller,
                spec,
                target,
                save,
                launch,
                options,
                Some(sink),
            )
            .await;
        let _ = done_tx.send(());
        result
    };
    // Owns the receiver: once a write fails, later stages go nowhere.
    let write_stages = async move {
        let mut sent = 0usize;
        let mut done = false;
        // Bounded: the teleport ends, and closing the channel then ends this.
        loop {
            let stage = tokio::select! {
                s = rx.recv() => s,
                _ = &mut done_rx, if !done => {
                    done = true;
                    rx.close();
                    continue;
                }
            };
            let Some(stage) = stage else {
                return Ok::<(), std::io::Error>(());
            };
            if sent < MAX_STAGE_FRAMES {
                sent += 1;
                let frame = serde_json::to_vec(&Response::stage(stage)).unwrap_or_default();
                write_reply(stream, &frame).await?;
            }
        }
    };
    let (result, written) = tokio::join!(work, write_stages);
    written.ok()?;
    Some(match result {
        Ok(v) => Response::ok(v),
        Err(e) => Response::err(&e),
    })
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// How a client checks the server.
#[derive(Clone, Debug)]
pub enum ServerCheck {
    /// The server must satisfy this policy's first-party requirement.
    Require(TrustPolicy),
    /// No check (tests, and debug builds with
    /// `CUA_KEYVAULT_ALLOW_UNVERIFIED_DAEMON=1`).
    Unverified,
}

impl ServerCheck {
    /// Production in release builds. Debug builds may opt out with
    /// `CUA_KEYVAULT_ALLOW_UNVERIFIED_DAEMON=1` (unsigned dev daemons).
    pub fn default_for_build() -> Self {
        if cfg!(debug_assertions)
            && std::env::var("CUA_KEYVAULT_ALLOW_UNVERIFIED_DAEMON").as_deref() == Ok("1")
        {
            ServerCheck::Unverified
        } else {
            ServerCheck::Require(TrustPolicy::production())
        }
    }
}

/// The client's connection: the Keyvault socket, or on Windows its named
/// pipe. Peer verification ([`crate::caller::identify_peer`], the pipe's
/// [`crate::winpeer`]) exists for those only, so other OSes have no
/// connection type and [`KeyvaultClient::connect`] refuses.
#[cfg(unix)]
type ClientStream = tokio::net::UnixStream;
#[cfg(windows)]
type ClientStream = tokio::net::windows::named_pipe::NamedPipeClient;
#[cfg(not(any(unix, windows)))]
type ClientStream = NoConnection;

/// Uninhabited: no Keyvault connection exists on this OS.
#[cfg(not(any(unix, windows)))]
pub enum NoConnection {}

#[cfg(not(any(unix, windows)))]
impl tokio::io::AsyncRead for NoConnection {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match *self {}
    }
}

#[cfg(not(any(unix, windows)))]
impl tokio::io::AsyncWrite for NoConnection {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match *self {}
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match *self {}
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match *self {}
    }
}

/// A Keyvault client.
pub struct KeyvaultClient {
    stream: ClientStream,
    /// The server as verified at connect.
    pub server: Option<CallerIdentity>,
}

/// Why connecting failed.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// Nothing is listening: Cua is not installed or not running.
    #[error("the Cua Keyvault is not running at {0}")]
    NotRunning(PathBuf),
    /// The listener is not the Cua daemon.
    #[error("the process at {path} is not the Cua daemon ({who}); refusing to talk to it")]
    Impostor {
        /// Socket path.
        path: PathBuf,
        /// What it is.
        who: String,
    },
    /// Other failure.
    #[error("keyvault connect: {0}")]
    Other(String),
}

impl KeyvaultClient {
    /// Connects to `path` and verifies the server per `check`.
    #[cfg(unix)]
    pub async fn connect(
        path: &Path,
        check: ServerCheck,
    ) -> std::result::Result<Self, ConnectError> {
        // The socket's directory must be a 0700 dir this user owns before we
        // even connect: on Linux the server's signature is unverifiable, so an
        // unsafe directory (for example one a malicious $CUA_HOME points at) is
        // the phishing seam (red-team F16). No socket (or no directory) just
        // means Cua is not running: say so, since there is nothing to trust or
        // refuse yet (the daemon makes the directory 0700 when it binds).
        if std::fs::symlink_metadata(path).is_err() {
            return Err(ConnectError::NotRunning(path.to_path_buf()));
        }
        if let Some(parent) = path.parent() {
            crate::validate_socket_dir(parent).map_err(|e| ConnectError::Other(e.to_string()))?;
        }
        let stream = tokio::net::UnixStream::connect(path).await.map_err(|e| {
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) {
                ConnectError::NotRunning(path.to_path_buf())
            } else {
                ConnectError::Other(e.to_string())
            }
        })?;
        let server = match check {
            ServerCheck::Unverified => None,
            ServerCheck::Require(policy) => {
                let id = identify_peer_async(&stream, policy)
                    .await
                    .map_err(|e| ConnectError::Other(e.to_string()))?;
                if !id.first_party {
                    return Err(ConnectError::Impostor {
                        path: path.to_path_buf(),
                        who: id.display(),
                    });
                }
                Some(id)
            }
        };
        Ok(Self { stream, server })
    }

    /// Connects to the Keyvault pipe that stands for `path` and verifies the
    /// server's process and signature per `check`.
    #[cfg(windows)]
    pub async fn connect(
        path: &Path,
        check: ServerCheck,
    ) -> std::result::Result<Self, ConnectError> {
        let stream = crate::winpipe::open_client(&crate::winpipe::pipe_name(path))
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    ConnectError::NotRunning(path.to_path_buf())
                } else {
                    ConnectError::Other(e.to_string())
                }
            })?;
        let server = match check {
            ServerCheck::Unverified => None,
            ServerCheck::Require(policy) => {
                let id =
                    identify_pipe_peer_async(&stream, policy, crate::winpeer::PipeSide::Server)
                        .await
                        .map_err(|e| ConnectError::Other(e.to_string()))?;
                if !id.first_party {
                    return Err(ConnectError::Impostor {
                        path: path.to_path_buf(),
                        who: id.display(),
                    });
                }
                Some(id)
            }
        };
        Ok(Self { stream, server })
    }

    /// Connects to `path`: the Keyvault IPC needs a verified peer, which this
    /// OS has no way to give.
    #[cfg(not(any(unix, windows)))]
    pub async fn connect(
        path: &Path,
        check: ServerCheck,
    ) -> std::result::Result<Self, ConnectError> {
        let _ = (path, check);
        Err(ConnectError::Other(
            "the Cua Keyvault is not available on this OS yet".into(),
        ))
    }

    /// Connects to the default socket.
    pub async fn connect_default() -> std::result::Result<Self, ConnectError> {
        let path = crate::default_socket()
            .ok_or_else(|| ConnectError::Other("HOME and CUA_HOME are unset".into()))?;
        Self::connect(&path, ServerCheck::default_for_build()).await
    }

    /// Sends one request and returns the raw result.
    pub async fn call(&mut self, req: &Request) -> Result<Value> {
        self.call_with_stages(req, &mut |_| {}).await
    }

    /// [`Self::call`], handing each stage frame before the reply to `on`.
    async fn call_with_stages(
        &mut self,
        req: &Request,
        on: &mut (dyn FnMut(TeleportStage) + Send),
    ) -> Result<Value> {
        let mut bytes = serde_json::to_vec(req)?;
        let written = write_frame(&mut self.stream, &bytes).await;
        // `init`, `unlock` and `verify_passphrase` frames carry a passphrase.
        bytes.zeroize();
        written?;
        // Bounded: the server sends at most MAX_STAGE_FRAMES before the reply.
        let mut resp = None;
        for _ in 0..=MAX_STAGE_FRAMES {
            let mut frame = read_frame(&mut self.stream)
                .await?
                .ok_or_else(|| Error::Backend("the Keyvault closed the connection".into()))?;
            let parsed = serde_json::from_slice::<Response>(&frame);
            frame.zeroize();
            let r = parsed?;
            match r.stage {
                Some(s) => on(s),
                None => {
                    resp = Some(r);
                    break;
                }
            }
        }
        let resp = resp.ok_or_else(|| Error::Backend("too many progress frames".into()))?;
        if resp.ok {
            Ok(resp.result.unwrap_or(Value::Null))
        } else {
            let e = resp.error.unwrap_or(WireError {
                code: "internal".into(),
                message: "unknown error".into(),
            });
            Err(wire_to_error(e))
        }
    }

    async fn typed<T: serde::de::DeserializeOwned>(&mut self, req: &Request) -> Result<T> {
        Ok(serde_json::from_value(self.call(req).await?)?)
    }

    /// Status.
    pub async fn status(&mut self) -> Result<Status> {
        self.typed(&Request::Status).await
    }
    /// Creates the vault (first party; the daemon asks for presence).
    /// Returns the recovery key when one was asked for: show it once.
    pub async fn init(&mut self, req: InitRequest) -> Result<Option<String>> {
        let v = self.call(&Request::Init(req)).await?;
        Ok(v.get("recovery_key")
            .and_then(Value::as_str)
            .map(str::to_string))
    }
    /// Unlocks with the OS key store (no credential), a passphrase or the
    /// recovery key (first party).
    pub async fn unlock(&mut self, req: UnlockRequest) -> Result<()> {
        self.call(&Request::Unlock(req)).await.map(|_| ())
    }
    /// Checks the passphrase, locked or unlocked, changing nothing (first
    /// party).
    pub async fn verify_passphrase(&mut self, req: VerifyPassphraseRequest) -> Result<()> {
        self.call(&Request::VerifyPassphrase(req)).await.map(|_| ())
    }
    /// Locks (first party).
    pub async fn lock(&mut self) -> Result<()> {
        self.call(&Request::Lock).await.map(|_| ())
    }
    /// Every item, page by page. Names are present only inside the browse
    /// window ([`Self::browse`]).
    pub async fn list_items(&mut self) -> Result<ItemPage> {
        let mut all = ItemPage::default();
        loop {
            let page: ItemPage = self
                .typed(&Request::ListItems {
                    offset: all.items.len(),
                    limit: None,
                })
                .await?;
            let empty = page.items.is_empty();
            all.total = page.total;
            all.names_visible = page.names_visible;
            all.items.extend(page.items);
            if empty || all.items.len() >= all.total {
                return Ok(all);
            }
        }
    }
    /// Site icons, empty while the browse window is closed.
    pub async fn list_favicons(&mut self) -> Result<Vec<SiteIcon>> {
        let v = self.call(&Request::ListFavicons).await?;
        serde_json::from_value(v).map_err(|e| Error::Invalid(e.to_string()))
    }
    /// Opens the browse window (the daemon asks for presence). Returns when
    /// it closes, Unix ms.
    pub async fn browse(&mut self) -> Result<u64> {
        let v = self.call(&Request::Browse).await?;
        Ok(v.get("browse_until_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }
    /// Closes the browse window.
    pub async fn end_browse(&mut self) -> Result<()> {
        self.call(&Request::EndBrowse).await.map(|_| ())
    }
    /// Deletes items and wipes their live copies. Returns the wiped imports.
    pub async fn delete_items(&mut self, ids: Vec<String>) -> Result<Vec<String>> {
        self.typed(&Request::DeleteItems { ids }).await
    }
    /// Locks or unlocks items together (unlocking asks for presence once).
    pub async fn set_locked(&mut self, ids: Vec<String>, locked: bool) -> Result<LockOutcome> {
        self.typed(&Request::SetLocked { ids, locked }).await
    }
    /// "Never ask again" on the unlock prompt.
    pub async fn set_skip_unlock_prompt(&mut self, on: bool) -> Result<()> {
        self.call(&Request::SetSkipUnlockPrompt { on })
            .await
            .map(|_| ())
    }
    /// Inventory.
    pub async fn inventory(&mut self, app: &str, profile: Option<&str>) -> Result<Inventory> {
        self.typed(&Request::Inventory {
            app: app.into(),
            profile: profile.map(Into::into),
        })
        .await
    }
    /// Whether a teleport of `app` can work now.
    pub async fn readiness(
        &mut self,
        app: &str,
        profile: Option<&str>,
    ) -> Result<crate::broker::Readiness> {
        self.typed(&Request::Readiness {
            app: app.into(),
            profile: profile.map(Into::into),
        })
        .await
    }
    /// Import.
    pub async fn import(&mut self, spec: ImportSpec) -> Result<ImportReport> {
        self.typed(&Request::Import(spec)).await
    }
    /// Import a browser's saved passwords (first party; presence).
    pub async fn import_passwords(&mut self, spec: PasswordImportSpec) -> Result<ImportReport> {
        self.typed(&Request::ImportPasswords(spec)).await
    }
    /// Sign in to a site in a Space with a saved password.
    pub async fn login(&mut self, req: LoginRequest) -> Result<LoginOutcome> {
        self.typed(&Request::Login(req)).await
    }
    /// Request access.
    pub async fn request_access(&mut self, req: AccessRequest) -> Result<PendingView> {
        self.typed(&Request::RequestAccess(req)).await
    }
    /// Await a decision.
    pub async fn await_decision(
        &mut self,
        request_id: &str,
        timeout: Duration,
    ) -> Result<Decision> {
        self.typed(&Request::AwaitDecision {
            request_id: request_id.into(),
            timeout_ms: Some(timeout.as_millis() as u64),
        })
        .await
    }
    /// Pending.
    pub async fn list_pending(&mut self) -> Result<Vec<PendingView>> {
        self.typed(&Request::ListPending).await
    }
    /// Approve.
    pub async fn approve(&mut self, request_id: &str, options: ApproveOptions) -> Result<Grant> {
        self.typed(&Request::Approve {
            request_id: request_id.into(),
            options,
        })
        .await
    }
    /// Deny.
    pub async fn deny(&mut self, request_id: &str) -> Result<()> {
        self.typed(&Request::Deny {
            request_id: request_id.into(),
        })
        .await
    }
    /// Teleport.
    pub async fn teleport(&mut self, req: TeleportRequest) -> Result<TeleportOutcome> {
        self.teleport_with_options(req, DeliveryOptions::default())
            .await
    }
    /// [`Self::teleport`] with the user's [`DeliveryOptions`].
    pub async fn teleport_with_options(
        &mut self,
        request: TeleportRequest,
        options: DeliveryOptions,
    ) -> Result<TeleportOutcome> {
        self.typed(&Request::Teleport { request, options }).await
    }
    /// Import and immediately teleport in one call, one presence
    /// confirmation (first party). `save`: keep the captured item(s) in the
    /// vault afterward, or forget them once delivery completes.
    pub async fn import_and_teleport(
        &mut self,
        spec: ImportSpec,
        target: String,
        save: bool,
    ) -> Result<TeleportOutcome> {
        self.typed(&Request::ImportAndTeleport {
            spec,
            target,
            save,
            progress: false,
            launch: true,
            options: DeliveryOptions::default(),
        })
        .await
    }
    /// [`Self::import_and_teleport`], telling `on` each [`TeleportStage`]
    /// as the daemon reaches it.
    pub async fn import_and_teleport_with_progress(
        &mut self,
        spec: ImportSpec,
        target: String,
        save: bool,
        on: impl FnMut(TeleportStage) + Send,
    ) -> Result<TeleportOutcome> {
        self.import_and_teleport_launching(spec, target, save, true, on)
            .await
    }
    /// [`Self::import_and_teleport_with_progress`] with an explicit `launch`
    /// (whether the Space opens the app once it is imported).
    pub async fn import_and_teleport_launching(
        &mut self,
        spec: ImportSpec,
        target: String,
        save: bool,
        launch: bool,
        on: impl FnMut(TeleportStage) + Send,
    ) -> Result<TeleportOutcome> {
        self.import_and_teleport_with_options(
            spec,
            target,
            save,
            launch,
            DeliveryOptions::default(),
            on,
        )
        .await
    }
    /// [`Self::import_and_teleport_launching`] with the user's
    /// [`DeliveryOptions`].
    pub async fn import_and_teleport_with_options(
        &mut self,
        spec: ImportSpec,
        target: String,
        save: bool,
        launch: bool,
        options: DeliveryOptions,
        mut on: impl FnMut(TeleportStage) + Send,
    ) -> Result<TeleportOutcome> {
        let v = self
            .call_with_stages(
                &Request::ImportAndTeleport {
                    spec,
                    target,
                    save,
                    progress: true,
                    launch,
                    options,
                },
                &mut on,
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }
    /// Release.
    pub async fn release(&mut self, target: &str) -> Result<Vec<String>> {
        self.typed(&Request::Release {
            target: target.into(),
        })
        .await
    }
    /// Grants.
    pub async fn list_grants(&mut self) -> Result<Vec<Grant>> {
        self.typed(&Request::ListGrants).await
    }
    /// Rules.
    pub async fn list_rules(&mut self) -> Result<Vec<UnattendedRule>> {
        self.typed(&Request::ListRules).await
    }
    /// Deliveries.
    pub async fn list_deliveries(&mut self) -> Result<Vec<Delivery>> {
        self.typed(&Request::ListDeliveries).await
    }
    /// Audit.
    pub async fn audit(&mut self, limit: usize) -> Result<Vec<AuditEntry>> {
        self.typed(&Request::Audit { limit: Some(limit) }).await
    }
    /// Verify audit.
    pub async fn verify_audit(&mut self) -> Result<VerificationView> {
        self.typed(&Request::VerifyAudit).await
    }
    /// Kill switch.
    pub async fn set_disabled(&mut self, disabled: bool) -> Result<()> {
        self.typed(&Request::SetDisabled { disabled }).await
    }
    /// Auto-wipe of delivered copies.
    pub async fn set_auto_wipe(&mut self, on: bool) -> Result<()> {
        self.typed(&Request::SetAutoWipe { on }).await
    }
}

/// Maps a wire error back to [`Error`]. The wire message is the error's
/// display, so what the display adds around the message is taken off again:
/// the rebuilt error doesn't repeat it.
pub fn wire_to_error(e: WireError) -> Error {
    let rebuild = |error: fn(String) -> Error| {
        let shown = error(String::new()).to_string();
        let inner = e.message.strip_prefix(&shown);
        error(inner.unwrap_or(&e.message).to_string())
    };
    match e.code.as_str() {
        "locked" => Error::Locked,
        "no_vault" => {
            let fix = Error::NoVault(String::new()).to_string();
            Error::NoVault(e.message.strip_suffix(&fix).unwrap_or(&e.message).into())
        }
        "disabled" => Error::Disabled,
        "forbidden" => rebuild(Error::Forbidden),
        "presence_failed" => rebuild(Error::PresenceFailed),
        "denied" => rebuild(Error::Denied),
        "replay" | "expired" => rebuild(Error::Capability),
        "not_found" => rebuild(Error::NotFound),
        "invalid" => rebuild(Error::Invalid),
        "unsupported" => rebuild(Error::Unsupported),
        "rate_limited" => rebuild(Error::RateLimited),
        "host_effects_refused" => rebuild(Error::HostEffectsRefused),
        _ => Error::Backend(e.message),
    }
}

#[cfg(all(test, any(unix, windows)))]
mod peer_verify_tests {
    use super::*;

    #[tokio::test]
    async fn peer_verify_bounds_concurrency_and_times_out_stalled_checks() {
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        // A stalled blocking call (e.g. hostile FUSE) times out without hanging
        // the caller, and keeps holding its semaphore permit until it exits so
        // concurrent callers cannot exhaust the blocking thread pool.
        let err = run_peer_verify(sem.clone(), Duration::from_millis(40), move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            Ok(CallerIdentity::for_tests("stalled", false))
        })
        .await
        .unwrap_err();
        assert!(matches!(err, crate::caller::PeerError::Unavailable(_)));
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(sem.available_permits(), 0);

        // While the stalled thread holds the only slot, another check fails
        // closed on contention without invoking the closure.
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_clone = ran.clone();
        let contended = run_peer_verify(sem.clone(), Duration::from_millis(40), move || {
            ran_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(CallerIdentity::for_tests("second", false))
        })
        .await
        .unwrap_err();
        assert!(matches!(
            contended,
            crate::caller::PeerError::Unavailable(_)
        ));
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));

        // Once the stalled thread exits, its permit is returned and a new check
        // succeeds.
        drop(release_tx);
        let ok = run_peer_verify(sem, Duration::from_secs(1), || {
            Ok(CallerIdentity::for_tests("recovered", true))
        })
        .await
        .unwrap();
        assert!(ok.first_party);
    }

    #[tokio::test]
    async fn peer_verify_never_runs_more_checks_than_the_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sem = Arc::new(tokio::sync::Semaphore::new(
            MAX_CONCURRENT_PEER_VERIFICATIONS,
        ));
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut checks = tokio::task::JoinSet::new();
        for _ in 0..MAX_CONCURRENT_PEER_VERIFICATIONS * 4 {
            let (sem, running, peak) = (sem.clone(), running.clone(), peak.clone());
            checks.spawn(run_peer_verify(sem, PEER_VERIFY_TIMEOUT, move || {
                peak.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                running.fetch_sub(1, Ordering::SeqCst);
                Ok(CallerIdentity::for_tests("peer", false))
            }));
        }
        while let Some(done) = checks.join_next().await {
            done.unwrap().unwrap();
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            MAX_CONCURRENT_PEER_VERIFICATIONS
        );
    }

    /// Both ends of a pipe are identified off the async worker, through the
    /// same slots and deadline as on Unix.
    #[cfg(windows)]
    #[tokio::test]
    async fn pipe_peers_are_verified_within_the_shared_bounds() {
        use crate::winpeer::PipeSide;
        let name = crate::winpipe::pipe_name(Path::new(&format!(
            r"C:\cua-test-verify-{}\keyvault.sock",
            std::process::id()
        )));
        let server = crate::winpipe::create_server(&name, true).unwrap();
        let client = crate::winpipe::open_client(&name).await.unwrap();
        server.connect().await.unwrap();
        let policy = TrustPolicy::production();
        let me = std::process::id() as i32;
        let peer = identify_pipe_peer_async(&server, policy.clone(), PipeSide::Client).await;
        assert_eq!(peer.unwrap().pid, me);
        let peer = identify_pipe_peer_async(&client, policy.clone(), PipeSide::Server).await;
        assert_eq!(peer.unwrap().pid, me);

        // With every slot taken the check gives up at the deadline.
        let _slots = peer_verify_semaphore()
            .acquire_many(MAX_CONCURRENT_PEER_VERIFICATIONS as u32)
            .await
            .unwrap();
        tokio::time::pause();
        let start = tokio::time::Instant::now();
        let refused = identify_pipe_peer_async(&server, policy, PipeSide::Client).await;
        assert!(matches!(
            refused,
            Err(crate::caller::PeerError::Unavailable(_))
        ));
        assert!(start.elapsed() >= PEER_VERIFY_TIMEOUT);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Red-team F16: the socket-directory guard accepts a 0700 dir this user
    /// owns and refuses one reachable by other users.
    #[test]
    fn socket_dir_guard_requires_a_private_owned_dir() {
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(crate::validate_socket_dir(d.path()).is_ok());
        // Loosen to 0755: refused.
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            crate::validate_socket_dir(d.path()),
            Err(Error::Forbidden(_))
        ));
        // Group-readable is also refused.
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(matches!(
            crate::validate_socket_dir(d.path()),
            Err(Error::Forbidden(_))
        ));
        // Restore so TempDir cleanup can remove it.
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// A loose `$CUA_HOME` with no socket in it is "not running", not a
    /// refusal: there is nothing to connect to (a user's existing 0755
    /// `~/.cua` before the daemon first binds and tightens it).
    #[tokio::test]
    async fn no_socket_in_a_loose_dir_is_not_running() {
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = d.path().join("keyvault.sock");
        let err = KeyvaultClient::connect(&path, ServerCheck::Unverified)
            .await
            .err()
            .expect("no server");
        assert!(
            matches!(&err, ConnectError::NotRunning(p) if *p == path),
            "{err:?}"
        );
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// Red-team F16: the daemon binds only inside a private directory (it forces
    /// 0700), and a client refuses to connect through a directory reachable by
    /// other users (the Linux phishing seam), rather than talking to whatever
    /// is there. Uses a short `/tmp` base so the socket path stays under
    /// `SUN_LEN`.
    #[tokio::test]
    async fn bind_is_private_and_connect_refuses_an_unsafe_dir() {
        let d = tempfile::Builder::new()
            .prefix("kv")
            .tempdir_in("/tmp")
            .unwrap();
        let sock = d.path().join("s.sock");

        // Binding succeeds and the directory ends up 0700 regardless of umask.
        let listener = bind(&sock).await.unwrap();
        drop(listener);
        std::fs::remove_file(&sock).ok();
        let mode = std::fs::metadata(d.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "bind must leave the socket dir private");

        // Loosen the directory and place a file where the socket would be: a
        // client refuses to connect through it (never reaches the syscall).
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&sock, b"").ok();
        let cerr = KeyvaultClient::connect(&sock, ServerCheck::Unverified)
            .await
            .err();
        assert!(
            matches!(cerr, Some(ConnectError::Other(_))),
            "an unsafe socket dir must be refused at connect: {cerr:?}"
        );
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[tokio::test]
    async fn bind_succeeds_for_parent_paths_near_unix_socket_limit() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::FileTypeExt;

        let base = tempfile::Builder::new()
            .prefix("kv")
            .tempdir_in("/tmp")
            .unwrap();
        let base_len = base.path().as_os_str().as_bytes().len();
        let cwd_before = std::env::current_dir().unwrap();

        assert_eq!(STAGING_SUFFIX_LEN, "/.k12345678/s".len());
        const { assert!(STAGING_SUFFIX_LEN < "/keyvault.sock".len()) };

        let cases: &[(usize, &str)] = &[
            (60, "keyvault.sock"),
            (75, "keyvault.sock"),
            (
                MAX_UNIX_SOCKET_PATH - "/keyvault.sock".len(),
                "keyvault.sock",
            ),
            (MAX_UNIX_SOCKET_PATH - STAGING_SUFFIX_LEN, "123456789012"),
            (MAX_UNIX_SOCKET_PATH - STAGING_SUFFIX_LEN + 1, "s"),
            (MAX_UNIX_SOCKET_PATH - "/s".len(), "s"),
        ];

        for (idx, &(parent_len, name)) in cases.iter().enumerate() {
            assert!(parent_len > base_len + 2);
            let pad = parent_len - base_len - 1;
            let prefix = format!("{idx}");
            let dir_name = format!("{prefix}{}", "a".repeat(pad - prefix.len()));
            let parent = base.path().join(dir_name);
            assert_eq!(parent.as_os_str().as_bytes().len(), parent_len);
            let sock = parent.join(name);

            // Seed a stale socket to verify bind replaces it at long paths too.
            std::fs::create_dir_all(&parent).unwrap();
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
            drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());

            let listener = bind(&sock).await.unwrap_or_else(|e| {
                panic!(
                    "bind failed for parent_len={parent_len}, sock_len={}: {e:?}",
                    sock.as_os_str().as_bytes().len()
                )
            });

            assert_eq!(
                std::env::current_dir().unwrap(),
                cwd_before,
                "bind must never alter process cwd for parent_len={parent_len}"
            );
            let parent_mode = std::fs::symlink_metadata(&parent)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(parent_mode, 0o700);
            let sock_md = std::fs::symlink_metadata(&sock).unwrap();
            assert!(sock_md.file_type().is_socket());
            assert_eq!(sock_md.permissions().mode() & 0o777, 0o600);

            // No leftover staging directory inside `parent`.
            let entries: Vec<_> = std::fs::read_dir(&parent)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(entries, vec![std::ffi::OsString::from(name)]);

            // Live listener answers connections and rejects a second bind.
            let (client, server) =
                tokio::join!(tokio::net::UnixStream::connect(&sock), listener.accept());
            client.expect("connect to bound socket at long path");
            server.expect("accept connection at long path");

            let busy_err = bind(&sock).await.expect_err("second bind must fail busy");
            assert!(
                is_busy_error(&busy_err),
                "expected busy error: {busy_err:?}"
            );

            drop(listener);
            std::fs::remove_file(&sock).unwrap();

            // A dangling symlink at `sock` must also be detected and replaced
            // without touching or creating its target.
            let missing_target = base.path().join(format!("missing-target-{idx}"));
            std::os::unix::fs::symlink(&missing_target, &sock).unwrap();
            let listener = bind(&sock).await.unwrap_or_else(|e| {
                panic!("bind failed replacing dangling symlink for parent_len={parent_len}: {e:?}")
            });
            assert!(!missing_target.exists());
            let sock_md = std::fs::symlink_metadata(&sock).unwrap();
            assert!(sock_md.file_type().is_socket());
            assert_eq!(sock_md.permissions().mode() & 0o777, 0o600);
            drop(listener);
            std::fs::remove_file(&sock).unwrap();
        }
    }

    /// Failing to connect is no proof that nobody serves the socket.
    #[tokio::test]
    async fn bind_leaves_a_live_socket_it_may_not_connect_to() {
        let base = tempfile::Builder::new()
            .prefix("kv")
            .tempdir_in("/tmp")
            .unwrap();
        let sock = base.path().join("run/keyvault.sock");
        let _live = bind(&sock).await.unwrap();
        let mode = |m| std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        if tokio::net::UnixStream::connect(&sock).await.is_ok() {
            return; // root: permissions do not apply
        }
        bind(&sock).await.expect_err("a live socket was taken over");
        mode(0o600);
        tokio::net::UnixStream::connect(&sock)
            .await
            .expect("the first listener still answers");
    }

    #[tokio::test]
    async fn bind_rejects_oversized_path_bare_name_and_symlink_parent() {
        use std::os::unix::ffi::OsStrExt;

        let base = tempfile::Builder::new()
            .prefix("kv")
            .tempdir_in("/tmp")
            .unwrap();
        let base_len = base.path().as_os_str().as_bytes().len();
        let over_parent_len = MAX_UNIX_SOCKET_PATH + 1 - "/keyvault.sock".len();
        let over_parent = base.path().join("x".repeat(over_parent_len - base_len - 1));
        let over_sock = over_parent.join("keyvault.sock");
        assert_eq!(
            over_sock.as_os_str().as_bytes().len(),
            MAX_UNIX_SOCKET_PATH + 1
        );

        let err = bind(&over_sock)
            .await
            .expect_err("path above SUN_LEN must be rejected");
        assert!(matches!(err, Error::Invalid(_)), "{err:?}");
        assert!(!is_busy_error(&err));
        assert!(
            !over_parent.exists(),
            "oversized path must be rejected before creating parent or staging dirs"
        );

        let bare_err = bind(Path::new("keyvault.sock"))
            .await
            .expect_err("bare filename without parent must be rejected");
        assert!(matches!(bare_err, Error::Invalid(_)), "{bare_err:?}");

        let real_dir = base.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link_dir = base.path().join("link");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let link_err = bind(&link_dir.join("keyvault.sock"))
            .await
            .expect_err("symlink parent must be rejected");
        assert!(matches!(link_err, Error::Forbidden(_)), "{link_err:?}");
        let real_mode = std::fs::symlink_metadata(&real_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            real_mode, 0o755,
            "rejecting symlink parent must not chmod its target directory"
        );

        let missing_dir = base.path().join("missing-parent-target");
        let dangling_parent = base.path().join("dangling-link");
        std::os::unix::fs::symlink(&missing_dir, &dangling_parent).unwrap();
        let dangling_err = bind(&dangling_parent.join("keyvault.sock"))
            .await
            .expect_err("dangling symlink parent must be rejected");
        assert!(
            matches!(dangling_err, Error::Forbidden(_)),
            "{dangling_err:?}"
        );
        assert!(!missing_dir.exists());

        let file_parent = base.path().join("not-a-dir");
        std::fs::write(&file_parent, b"").unwrap();
        let file_err = bind(&file_parent.join("keyvault.sock"))
            .await
            .expect_err("regular file parent must be rejected");
        assert!(matches!(file_err, Error::Forbidden(_)), "{file_err:?}");
    }

    /// Uploads in many small steps, then counts the delivery.
    #[derive(Default)]
    struct ChattyBackend {
        delivered: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::broker::Backend for ChattyBackend {
        fn resolve_target(&self, name: &str) -> Result<String> {
            Ok(format!("sandbox-{name}"))
        }
        fn inventory(&self, app: &str, _: Option<&str>) -> Result<crate::broker::Inventory> {
            Ok(crate::broker::Inventory {
                provider_id: app.into(),
                ..Default::default()
            })
        }
        fn capture(&self, spec: &ImportSpec) -> Result<Vec<crate::broker::Captured>> {
            let (meta, payload) = crate::record::file_record("app/session.json", 0o600, b"x")?
                .into_item(&spec.app, &spec.app, "Default", "full");
            Ok(vec![crate::broker::Captured { meta, payload }])
        }
        async fn deliver(
            &self,
            _: &crate::broker::Target,
            _: &str,
            _: &str,
            _: Vec<crate::model::PayloadEntry>,
            _: u64,
        ) -> Result<crate::broker::DeliveryOutcome> {
            self.delivered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::broker::DeliveryOutcome {
                import_id: "imp-1".into(),
                imported: vec!["app/session.json".into()],
                skipped: vec![],
                launched: false,
            })
        }
        async fn deliver_with_progress(
            &self,
            target: &crate::broker::Target,
            provider_id: &str,
            scope: &str,
            entries: Vec<crate::model::PayloadEntry>,
            expires_ms: u64,
            stage: StageSink,
        ) -> Result<crate::broker::DeliveryOutcome> {
            for done in 0..500 {
                stage(TeleportStage::Uploading { done, total: 500 });
                tokio::task::yield_now().await;
            }
            self.deliver(target, provider_id, scope, entries, expires_ms)
                .await
        }
        async fn wipe(&self, _: &str, _: Option<&str>, _: &str) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    /// A client that asked for progress and then stopped reading (Ctrl-Z
    /// during a teleport) does not stop the teleport.
    #[tokio::test]
    async fn a_client_that_stops_reading_does_not_stop_its_teleport() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(ChattyBackend::default());
        let broker = Arc::new(
            Broker::new(
                crate::broker::BrokerConfig {
                    dir: dir.path().join("keyvault"),
                    keychain_path: None,
                    os_protector: false,
                },
                backend.clone(),
                Arc::new(crate::broker::FakePresence::new(true)),
            )
            .unwrap(),
        );
        let cua = CallerIdentity::for_tests("com.trycua.cua", true);
        broker
            .init(
                &cua,
                InitRequest {
                    os_protector: false,
                    passphrase: Some("correct horse battery".into()),
                    recovery_key: false,
                },
            )
            .await
            .unwrap();
        // Room for a few stages only.
        let (mut client, server) = tokio::io::duplex(1024);
        let connection = tokio::spawn(serve_connection(server, cua, broker));
        let req = serde_json::to_vec(&Request::ImportAndTeleport {
            spec: ImportSpec {
                app: "editor".into(),
                whole_app: true,
                ..Default::default()
            },
            target: "dev-1".into(),
            save: false,
            progress: true,
            launch: false,
            options: DeliveryOptions::default(),
        })
        .unwrap();
        write_frame(&mut client, &req).await.unwrap();

        let delivered = tokio::time::timeout(Duration::from_secs(10), async {
            while backend.delivered.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(delivered.is_ok(), "the teleport waits for its client");

        // A client that reads again still gets every stage, then the reply.
        let mut frames = Vec::new();
        for _ in 0..502 {
            frames.push(read_frame(&mut client).await.unwrap().unwrap());
        }
        let text = |i: usize| String::from_utf8_lossy(&frames[i]).into_owned();
        assert!(text(0).contains("reading"), "{}", text(0));
        assert!(text(500).contains("499"), "{}", text(500));
        assert!(text(501).contains("session.json"), "{}", text(501));
        connection.abort();
    }

    /// A streaming `import_and_teleport`: stage frames, then the reply; the
    /// client hands each stage over in order and returns the outcome. The
    /// request opts in, so an older daemon that ignores the flag (one reply,
    /// no stages) still works.
    #[tokio::test]
    async fn teleport_stages_stream_before_the_reply() {
        let (client_end, mut server_end) = tokio::net::UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            let req = read_frame(&mut server_end).await.unwrap().unwrap();
            let req: Request = serde_json::from_slice(&req).unwrap();
            assert!(matches!(
                req,
                Request::ImportAndTeleport { progress: true, .. }
            ));
            for st in [
                TeleportStage::Reading,
                TeleportStage::Packing,
                TeleportStage::Uploading { done: 5, total: 10 },
                TeleportStage::Importing,
            ] {
                let f = serde_json::to_vec(&Response::stage(st)).unwrap();
                write_frame(&mut server_end, &f).await.unwrap();
            }
            let done = Response::ok(TeleportOutcome {
                authority: "interactive".into(),
                ..Default::default()
            });
            write_frame(&mut server_end, &serde_json::to_vec(&done).unwrap())
                .await
                .unwrap();
        });
        let mut client = KeyvaultClient {
            stream: client_end,
            server: None,
        };
        let mut seen = Vec::new();
        let out = client
            .import_and_teleport_with_progress(ImportSpec::default(), "dev-1".into(), false, |st| {
                seen.push(st)
            })
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(out.authority, "interactive");
        assert_eq!(
            seen,
            [
                TeleportStage::Reading,
                TeleportStage::Packing,
                TeleportStage::Uploading { done: 5, total: 10 },
                TeleportStage::Importing,
            ]
        );
        // On the wire a stage is tagged and the reply carries none.
        let wire = serde_json::to_value(Response::stage(TeleportStage::Uploading {
            done: 1,
            total: 2,
        }))
        .unwrap();
        assert_eq!(wire["stage"]["stage"], "uploading");
        assert!(
            serde_json::to_value(Response::ok(1))
                .unwrap()
                .get("stage")
                .is_none()
        );
        // An older client's request (no flag) asks for no stages.
        let old: Request = serde_json::from_str(
            r#"{"op":"import_and_teleport","spec":{"app":"chrome"},"target":"t"}"#,
        )
        .unwrap();
        assert!(matches!(
            old,
            Request::ImportAndTeleport {
                progress: false,
                launch: true,
                options: DeliveryOptions {
                    close_running_app: false,
                    relay_plaintext_ack: false,
                },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn an_answer_over_the_frame_limit_is_an_error_and_keeps_the_connection() {
        let d = tempfile::tempdir().unwrap();
        let broker = Arc::new(crate::broker::tests::broker(d.path()));
        let (client_end, server_end) = tokio::net::UnixStream::pair().unwrap();
        let caller = CallerIdentity::for_tests("com.trycua.cua", true);
        let server = tokio::spawn(serve_connection(server_end, caller, broker));
        let mut client = KeyvaultClient {
            stream: client_end,
            server: None,
        };
        // Fits as a request; the refusal quotes it, escaped twice over.
        let login = LoginRequest {
            url: "\\".repeat(MAX_FRAME / 2 - 1024),
            target: "dev-1".into(),
            ..Default::default()
        };
        let err = client.login(login).await.unwrap_err();
        assert!(
            matches!(&err, Error::Invalid(m) if m.contains("the limit is")),
            "{err}"
        );
        assert!(client.status().await.is_ok(), "still connected");
        drop(client);
        server.await.unwrap();
    }

    #[test]
    fn the_default_socket_follows_cua_env() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path().to_str().unwrap();
        temp_env(
            &[
                ("CUA_HOME", None),
                ("HOME", Some(h)),
                ("USERPROFILE", Some(h)),
                ("CUA_ENV", Some("staging")),
            ],
            || {
                let sock = crate::default_socket().unwrap();
                assert_eq!(sock, d.path().join(".cua/envs/staging/keyvault.sock"));
            },
        );
        temp_env(
            &[
                ("CUA_HOME", None),
                ("HOME", Some(h)),
                ("USERPROFILE", Some(h)),
                ("CUA_ENV", None),
            ],
            || {
                assert_eq!(
                    crate::default_socket().unwrap(),
                    d.path().join(".cua/keyvault.sock")
                )
            },
        );
    }

    #[test]
    fn cua_home_override_outside_the_real_home_is_untrusted() {
        // No override -> trusted (~/.cua).
        temp_env(&[("CUA_HOME", None)], || {
            assert!(crate::cua_home_within_real_home());
        });
        // Override inside HOME -> trusted; outside -> untrusted.
        let home = tempfile::tempdir().unwrap();
        let inside = home.path().join(".cua");
        std::fs::create_dir_all(&inside).unwrap();
        let outside = tempfile::tempdir().unwrap();
        temp_env(
            &[
                ("HOME", Some(home.path().to_str().unwrap())),
                ("CUA_HOME", Some(inside.to_str().unwrap())),
            ],
            || assert!(crate::cua_home_within_real_home()),
        );
        temp_env(
            &[
                ("HOME", Some(home.path().to_str().unwrap())),
                ("CUA_HOME", Some(outside.path().to_str().unwrap())),
            ],
            || assert!(!crate::cua_home_within_real_home()),
        );
    }

    /// Sets env vars for the closure, restoring them after. Serialized by a
    /// mutex so concurrent env tests do not race.
    fn temp_env(vars: &[(&str, Option<&str>)], f: impl FnOnce()) {
        use std::sync::Mutex;
        static LOCK: Mutex<()> = Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved: Vec<(String, Option<std::ffi::OsString>)> = vars
            .iter()
            .map(|(k, _)| (k.to_string(), std::env::var_os(k)))
            .collect();
        for (k, v) in vars {
            match v {
                Some(v) => unsafe { std::env::set_var(k, v) },
                None => unsafe { std::env::remove_var(k) },
            }
        }
        f();
        for (k, v) in saved {
            match v {
                Some(v) => unsafe { std::env::set_var(&k, v) },
                None => unsafe { std::env::remove_var(&k) },
            }
        }
    }
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod wire_error_tests {
    use super::*;

    #[test]
    fn no_vault_reads_cleanly_and_survives_the_wire() {
        let e = Error::NoVault("the Keyvault is not set up".into());
        assert_eq!(
            e.to_string(),
            "the Keyvault is not set up; run `cua keyvault init`"
        );
        let wire = WireError {
            code: error_code(&e).into(),
            message: e.to_string(),
        };
        let back = wire_to_error(wire);
        assert_eq!(back.to_string(), e.to_string());
    }

    #[test]
    fn an_error_reads_the_same_on_both_ends_of_the_wire() {
        let kinds: [fn(String) -> Error; 8] = [
            Error::Forbidden,
            Error::PresenceFailed,
            Error::Denied,
            Error::NotFound,
            Error::Invalid,
            Error::Unsupported,
            Error::RateLimited,
            Error::HostEffectsRefused,
        ];
        let kinds = kinds.map(|kind| kind("item 7".into()));
        let expired = Error::Capability("token expired".into());
        for e in kinds.into_iter().chain([expired, Error::WrongCredential]) {
            let wire = WireError {
                code: error_code(&e).into(),
                message: e.to_string(),
            };
            let back = wire_to_error(wire);
            if matches!(e, Error::WrongCredential) {
                // It has no code of its own.
                assert_eq!(back.to_string(), format!("invalid: {e}"));
            } else {
                assert_eq!(back.to_string(), e.to_string());
            }
        }
    }
}
