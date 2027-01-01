//! In-process mock cua-spacesd for tests (feature `testing`).
//!
//! Implements the generated `System`, `Process`, `Filesystem`, `Computer`,
//! `Windows`, `Accessibility`, `Stream`, `Teleport` (session import, and file
//! transfers into the in-memory files that keep both on a conflict) and
//! `Tunnel` (`Forward` plus the ticketed `/tunnel` WebSocket, which relays to
//! a real loopback port; advertise `tunnel.forward` to expose it) server traits with in-memory state, served over native gRPC
//! and gRPC-Web on one loopback port (like the real driver). Processes are
//! *simulated*; nothing is executed on the host. Supported fake programs
//! (the first word of the command line, or of `sh -c "<line>"`):
//!
//! - `echo <words…>`: prints the words to stdout.
//! - `fail <code>`: prints to stderr and exits with `code`.
//! - `ticker <n> <interval_ms>`: prints `tick <i>` n times.
//! - `cat`: echoes stdin until it is closed.
//! - `sleep <ms>`: exits 0 after `ms`.
//! - `cp <src> <dst>`, `rm [-f] <path...>`, `test -f|-e <path>`: act on the
//!   mock's in-memory files (the ones `Filesystem` reads and writes).
//! - `whoami`, `id -un`, `id -u`, `printf %s "$HOME"`: answer for the user
//!   the process runs as ([`MockState::process_user`]).
//! - `sudo [-u USER] [--] [env K=V...] PROGRAM...`: runs PROGRAM as USER
//!   (root without `-u`), unless the agent reports `run_as_mode` `none`.
//!
//! The agent is not root unless `run_as_mode` is `root`: a process or file
//! call that names no user runs as [`MOCK_AGENT_USER`], as on the Linux
//! images, so a client that leaves root unnamed is caught.
//!
//! Anything else exits 127 with an error. [`CutProxy`] is a TCP proxy that
//! severs every connection after a byte budget, for resume tests.

use crate::error::status_with_reason;
use cua_proto::env::v1::{
    self as pb, accessibility_service_server::*, agent_runs_service_server::*,
    computer_service_server::*, driver_service_server::*, filesystem_service_server::*,
    presence_service_server::*, process_service_server::*, stream_service_server::*,
    system_service_server::*, teleport_service_server::*, tunnel_service_server::*,
    windows_service_server::*,
};
use futures_util::StreamExt;
use http::{Request, Response};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc, oneshot},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, body::Body};

type Stream<T> = Pin<Box<dyn futures_util::Stream<Item = Result<T, Status>> + Send>>;

/// One call a mock's driver got ([`MockState::set_driver`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MockDriverCall {
    /// `CallTool`: the tool and its arguments, as anything on the path reads
    /// them.
    Tool(String, String),
    /// `CallSealedTool`: the envelope's bytes.
    Sealed(Vec<u8>),
}

/// A mock's driver: answers each call with its structured result (JSON), a
/// sealed one with the sealed answer's bytes.
pub type MockDriver = Arc<dyn Fn(MockDriverCall) -> Result<Vec<u8>, Status> + Send + Sync>;

/// How the mock authenticates callers.
#[derive(Clone, Default)]
pub struct MockAuth {
    /// Required env token (direct mode: `authorization`).
    pub token: Option<String>,
    /// Gateway emulation: required path prefix and gateway bearer. In this
    /// mode the env token is read from `x-cua-env-authorization`.
    pub gateway: Option<MockGateway>,
    /// Path prefix to strip without gateway checks (relay emulation, e.g.
    /// `/m/<machine-id>`).
    pub prefix: Option<String>,
}

impl std::fmt::Debug for MockAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockAuth")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("gateway", &self.gateway)
            .field("prefix", &self.prefix)
            .finish()
    }
}

/// Gateway emulation settings.
#[derive(Clone)]
pub struct MockGateway {
    /// Path prefix, e.g. `/m/<machine-id>`.
    pub prefix: String,
    /// Expected gateway bearer.
    pub bearer: String,
}

impl std::fmt::Debug for MockGateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockGateway")
            .field("prefix", &self.prefix)
            .field("bearer", &"<redacted>")
            .finish()
    }
}

/// Observations the tests assert on.
#[derive(Debug, Default)]
pub struct Observed {
    /// Last decoded principal.
    pub principal: Mutex<Option<pb::Principal>>,
    /// Last pointer action (debug string).
    pub pointer: Mutex<Vec<String>>,
    /// Keyboard actions (debug string).
    pub keyboard: Mutex<Vec<String>>,
    /// Requests seen by content-type family.
    pub grpc_web_requests: AtomicU64,
    /// Native gRPC requests.
    pub grpc_requests: AtomicU64,
    /// UploadChunk calls.
    pub upload_chunks: AtomicU64,
    /// WriteFile streams.
    pub write_file_streams: AtomicU64,
    /// `ReadFile` requests served through a bulk slot.
    pub bulk_reads: AtomicU64,
    /// `UploadChunk` requests served from a bulk slot.
    pub bulk_chunks: AtomicU64,
    /// Window and app actions (`activate w1`, `bounds w1 …`, `open …`).
    pub windows: Mutex<Vec<String>>,
    /// Accessibility actions (`act <element> <action> <value>`).
    pub accessibility: Mutex<Vec<String>>,
    /// Screenshot requests.
    pub screenshots: Mutex<Vec<pb::ScreenshotRequest>>,
    /// `(call, path, run_as)` of every `Stat`, `ListDir`, `MakeDir`, `Move`
    /// (the source), `Remove` and `ReadFile`, in order.
    pub fs_run_as: Mutex<Vec<(String, String, String)>>,
    /// `SystemService.Init` requests received, in order.
    pub inits: Mutex<Vec<pb::InitRequest>>,
}

impl Observed {
    /// The `run_as` of each recorded `call` on `path`.
    pub fn run_as_of(&self, call: &str, path: &str) -> Vec<String> {
        self.fs_run_as
            .lock()
            .unwrap()
            .iter()
            .filter(|(c, p, _)| c == call && p == path)
            .map(|(_, _, u)| u.clone())
            .collect()
    }
}

impl Svc {
    /// Records a file call's `run_as`, then checks it.
    fn run_as(&self, call: &str, path: &str, user: &str) -> Result<(), Status> {
        self.0
            .observed
            .fs_run_as
            .lock()
            .unwrap()
            .push((call.into(), path.into(), user.into()));
        check_run_as(user)
    }
}

/// What the mock records about a file besides its bytes: the user it was
/// written as and its extended attributes by full namespace.
#[derive(Default, Clone)]
struct FileAttrs {
    owner: String,
    /// namespace (for example `user.cua.meta.`) to key to value.
    metadata: HashMap<String, HashMap<String, String>>,
}

/// Users the mock's guest has. `run_as` of any other user is
/// `INVALID_ARGUMENT`, like a real guest without that account; `locked` is a
/// user the agent may not act as (`PERMISSION_DENIED`). `daytona` is the
/// sandbox user the Daytona gateway creates on a real guest.
pub const MOCK_USERS: &[&str] = &["root", "mock", "cua", "alice", "bob", "daytona"];
/// The user whose identity the mock's agent refuses to take.
pub const MOCK_LOCKED_USER: &str = "locked";
/// The user the mock agent runs as unless `run_as_mode` is `root`, like the
/// Linux images' unprivileged `cua` agent. A process or file call that names
/// no user runs as this one, never as root.
pub const MOCK_AGENT_USER: &str = "cua";

fn home_of(user: &str) -> String {
    if user == "root" {
        "/root".into()
    } else {
        format!("/home/{user}")
    }
}

/// `root` 0, the agent's `cua` 1000, other users from 1001.
fn uid_of(user: &str) -> u32 {
    match user {
        "root" => 0,
        MOCK_AGENT_USER => 1000,
        u => {
            1001 + MOCK_USERS
                .iter()
                .position(|m| *m == u)
                .unwrap_or(MOCK_USERS.len()) as u32
        }
    }
}

/// The `-u` user of a `sudo` command line (root without one) and the index
/// of the program it runs, past `--` and an `env K=V...` wrapper.
fn sudo_target(args: &[String]) -> (String, usize) {
    let mut user = "root".to_string();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        match a.as_str() {
            "-u" | "--user" => {
                user = args.get(i + 1).cloned().unwrap_or_default();
                i += 1;
            }
            "-g" | "-C" | "-D" | "-h" | "-p" | "-r" | "-t" | "-U" => i += 1,
            "--" => {
                i += 1;
                break;
            }
            a if a.starts_with("--user=") => user = a["--user=".len()..].into(),
            a if a.starts_with("-u") => user = a[2..].into(),
            a if a.starts_with('-') => {}
            _ => break,
        }
        i += 1;
    }
    if args.get(i).is_some_and(|a| a == "env") {
        i += 1;
        while args.get(i).is_some_and(|a| a.contains('=')) {
            i += 1;
        }
    }
    (user, i)
}

fn check_run_as(user: &str) -> Result<(), Status> {
    if user.is_empty() || MOCK_USERS.contains(&user) {
        return Ok(());
    }
    if user == MOCK_LOCKED_USER {
        return Err(fs_err(
            pb::ErrorReason::PermissionDenied,
            tonic::Code::PermissionDenied,
            &format!("cannot act as {user:?}: the mock agent may not take that identity"),
            &[],
        ));
    }
    Err(Status::invalid_argument(format!(
        "run_as user {user:?}: no such user"
    )))
}

fn mock_namespace(requested: &str) -> Result<String, Status> {
    if requested.is_empty() {
        return Ok("user.cua.meta.".into());
    }
    if requested.starts_with("user.") && requested.ends_with('.') && requested.len() <= 64 {
        return Ok(requested.into());
    }
    Err(Status::invalid_argument(format!(
        "xattr_namespace {requested:?} must start with \"user.\" and end with \".\""
    )))
}

#[derive(Default)]
struct Upload {
    path: String,
    header: pb::WriteFileHeader,
    data: Vec<u8>,
}

struct Proc {
    pid: u32,
    tag: String,
    /// The user it runs as.
    user: String,
    /// (offset, kind 0=stdout 1=stderr 2=pty, bytes)
    output: Vec<(u64, u8, Vec<u8>)>,
    end_offset: u64,
    scrollback: u64,
    end: Option<pb::ProcessEnd>,
    stdin: Option<mpsc::UnboundedSender<Option<Vec<u8>>>>,
    applied_seq: HashMap<String, u64>,
    changed: Arc<Notify>,
}

impl Proc {
    fn scrollback_start(&self) -> u64 {
        self.output.first().map(|o| o.0).unwrap_or(self.end_offset)
    }
}

/// A page of agent runs for a request's `after_run_id`.
pub type AgentRunsPage = fn(&str) -> pb::ListAgentRunsResponse;

/// What a test answers for a `sh -c` line: exit code, stdout and stderr, or
/// `None` to leave the line to the mock. On a multi-thread runtime it may block
/// while the mock serves other calls; on a current-thread one nothing else runs
/// until it returns.
pub type ScriptHandler =
    Arc<dyn Fn(&MockState, &str) -> Option<(i32, Vec<u8>, Vec<u8>)> + Send + Sync>;

/// Shared mock state.
#[derive(Default)]
pub struct MockState {
    files: Mutex<HashMap<String, Vec<u8>>>,
    /// Directories made with `MakeDir` (parents of files are implied).
    dirs: Mutex<std::collections::BTreeSet<String>>,
    /// The file standing in for the bulk disk ([`MockState::enable_bulk`]).
    /// The bulk lane is Unix only.
    #[cfg_attr(not(unix), allow(dead_code))]
    bulk: Mutex<Option<std::path::PathBuf>>,
    /// Files the kernel makes up ([`MockState::put_kernel_file`]), and
    /// whether each refuses to seek.
    kernel_files: Mutex<HashMap<String, bool>>,
    /// Owner and extended attributes of written files (`run_as`, `metadata`).
    file_attrs: Mutex<HashMap<String, FileAttrs>>,
    uploads: Mutex<HashMap<String, Upload>>,
    procs: Mutex<HashMap<u32, Proc>>,
    /// Statuses the next `SendInput` calls fail with
    /// ([`MockState::fail_next_inputs`]).
    input_failures: Mutex<VecDeque<tonic::Code>>,
    /// `StartProcess` requests received, in order.
    started: Mutex<Vec<pb::StartProcessRequest>>,
    /// Signals delivered through `SignalProcess` as `(pid, signal)`.
    signalled: Mutex<Vec<(u32, i32, bool)>>,
    next_pid: AtomicU32,
    clipboard: Mutex<(Option<String>, u64)>,
    cursor: Mutex<(f64, f64)>,
    windows: Mutex<Vec<pb::WindowInfo>>,
    /// Observations.
    pub observed: Observed,
    auth: MockAuth,
    /// Answer `GetCapabilities` with UNIMPLEMENTED (not a spacesd).
    pub refuse_capabilities: AtomicBool,
    /// Value reported for `GetCapabilitiesResponse::initialized` (default
    /// `false`).
    pub initialized: AtomicBool,
    /// When true, `SystemService.Init` sets [`Self::initialized`] to `true`.
    pub track_initialized: AtomicBool,
    /// Optional one-shot gate for the next `SystemService.Init`: signals the
    /// sender on entry and waits on the receiver before replying (for
    /// deterministic concurrency tests).
    pub init_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// Leave `fs.run_as` and `fs.xattr` out of `GetCapabilities`, like a
    /// spacesd that predates acting as another user and file metadata. The
    /// mock still honours the fields, as such a server would not.
    pub older_files: AtomicBool,
    /// The `mode` attribute of the `process.run_as` feature (`root`,
    /// `capabilities`, `sudo`, `none`). Empty: the feature is left out, like
    /// an agent that predates it.
    pub run_as_mode: Mutex<Option<String>>,
    /// Refuse a process with a `user` the way an unprivileged agent does
    /// ("cannot switch"), unless it is a `sudo` wrapper.
    pub switch_refused: AtomicBool,
    /// How many of the next `SendInput` calls apply their input and then fail
    /// with UNAVAILABLE, like a connection cut before the reply.
    pub lose_input_replies: AtomicU32,
    /// Processes started through `sudo`.
    pub sudo_runs: AtomicU64,
    /// Report pointer input as delivered in the foreground without moving
    /// the pointer (input that reached nothing).
    pub pointer_not_moved: AtomicBool,
    /// Accept `StartProcess` and never send a message on its stream (a
    /// relay stream that went silent).
    pub silent_start: AtomicBool,
    /// The `desktop` component `Health` reports (none: an older spacesd).
    pub desktop_health: Mutex<Option<pb::ComponentHealth>>,
    /// Extra supported features reported by `GetCapabilities` (for clients
    /// that gate on stream / window features).
    extra_features: Mutex<Vec<String>>,
    /// Features reported unsupported, with their limitation (a host that
    /// does not share its desktop).
    withheld_features: Mutex<Vec<(String, String)>>,
    /// Override the reported OS, including absence for an older host.
    pub os: Mutex<Option<Option<pb::OperatingSystem>>>,
    /// `GetCapabilities.version` (default `0.0.0-mock`).
    version: Mutex<Option<String>>,
    /// `GetCapabilitiesResponse::machine_seal_public_key` (S1); empty (an
    /// older guest) unless a test sets one with
    /// [`MockState::set_machine_seal_public_key`].
    machine_seal_public_key: Mutex<Vec<u8>>,
    /// `GetCapabilitiesResponse::machine_seal_guest_id`; empty unless a test
    /// sets one with [`MockState::set_machine_seal_guest_id`].
    machine_seal_guest_id: Mutex<String>,
    /// Answers `DriverService` calls ([`MockState::set_driver`]).
    driver: Mutex<Option<MockDriver>>,
    /// In-progress teleport imports by id.
    teleport_uploads: Mutex<HashMap<String, TeleportUpload>>,
    teleport_imports: Mutex<Vec<TeleportImport>>,
    /// The import offsets already refused once, while every chunk is
    /// ([`MockState::interrupt_every_teleport_chunk_once`]).
    teleport_interruptions: Mutex<Option<HashSet<u64>>>,
    /// In-progress file transfers by id.
    transfers: Mutex<HashMap<String, FileTransfer>>,
    /// `TeleportService.WipeImport` requests, in order.
    teleport_wipes: Mutex<Vec<pb::WipeImportRequest>>,
    /// The relay this mock was attached to (`SystemService.AttachRelay`),
    /// until `DetachRelay`.
    pub relay_attached: Mutex<Option<pb::AttachRelayRequest>>,
    /// Teleport apps `GetManifest` reports as unsupported.
    pub teleport_unsupported: Mutex<Vec<String>>,
    /// Presence: joined participants and their event streams.
    presence: Mutex<Vec<(String, PresenceSender)>>,
    next_participant: AtomicU32,
    /// The datagram channel `Join` offers in `joined` (none by default).
    presence_datagrams: Mutex<Option<pb::PresenceDatagrams>>,
    /// Tunnel forwards by ticket.
    forwards: Mutex<HashMap<String, MockForward>>,
    next_forward: AtomicU32,
    /// `/tunnel` WebSocket attaches (accepted and refused).
    tunnel_attaches: Mutex<Vec<TunnelAttach>>,
    /// Report `Diagnose` / `DiagnoseOnce` answer with (FAILED_PRECONDITION
    /// until set).
    diagnose_report: Mutex<Option<pb::DiagnoseReport>>,
    /// What `AgentRunsService.ListAgentRuns` serves, one run a page (none:
    /// UNIMPLEMENTED, like a spacesd that predates it).
    pub agent_runs: Mutex<Option<Vec<pb::AgentRunRecord>>>,
    /// Answers `AgentRunsService.ListAgentRuns` instead of `agent_runs`, from
    /// the request's `after_run_id` (a server that misbehaves).
    pub agent_runs_page: Mutex<Option<AgentRunsPage>>,
    /// `(text, stdout)`: a process whose arguments contain `text` prints
    /// `stdout` and exits 0, for scripts the mock does not simulate.
    pub canned_output: Mutex<Vec<(String, String)>>,
    /// The most bytes of output one event carries (0: each write whole), as
    /// the reads of a real guest end anywhere. The events are sent a moment
    /// apart: the client joins the ones that arrive together.
    pub output_chunk: AtomicUsize,
    /// Answers a `sh -c LINE` process before the simulated programs do, for
    /// tests that need a script's real effect ([`ScriptHandler`]).
    pub script_handler: Mutex<Option<ScriptHandler>>,
}

/// A `BeginReceiveFiles` transfer: its Downloads subdirectory, its entries
/// and the bytes received for each.
struct FileTransfer {
    subdir: String,
    entries: Vec<pb::TransferEntry>,
    data: Vec<Vec<u8>>,
}

fn no_transfer(id: &str) -> Status {
    Status::not_found(format!("unknown transfer {id:?}"))
}

#[derive(Clone)]
struct MockForward {
    id: String,
    port: u16,
    closed: Arc<tokio::sync::watch::Sender<bool>>,
}

/// One `/tunnel` WebSocket attach the mock saw.
#[derive(Clone, Debug, Default)]
pub struct TunnelAttach {
    /// Request path and query, as received (before prefix stripping).
    pub path: String,
    /// `authorization` header.
    pub authorization: Option<String>,
    /// `x-cua-env-authorization` header.
    pub env_authorization: Option<String>,
    /// Whether the attach was accepted.
    pub accepted: bool,
}

/// A joined participant's event stream.
type PresenceSender = mpsc::Sender<Result<pb::JoinResponse, Status>>;

/// An in-progress teleport import: (app, bytes, chunks).
type TeleportUpload = (String, Vec<u8>, usize);

/// A session bundle the mock's `TeleportService.ImportSession` accepted
/// (verified against its SHA-256; nothing is imported anywhere).
#[derive(Clone, Debug)]
pub struct TeleportImport {
    /// Client-chosen import id.
    pub import_id: String,
    /// Provider / app id.
    pub app: String,
    /// The whole bundle.
    pub bundle: Vec<u8>,
    /// Chunks it arrived in.
    pub chunks: usize,
    /// Import options on the final chunk.
    pub options: pb::ImportOptions,
}

impl MockState {
    /// Forgets every process, as a spacesd that restarted has: a later
    /// `ConnectProcess` for one answers `ProcessNotFound`.
    pub fn forget_processes(&self) {
        self.procs.lock().unwrap().clear();
    }

    /// Fails the next `SendInput` calls, one per code, without applying
    /// their input.
    pub fn fail_next_inputs(&self, codes: impl IntoIterator<Item = tonic::Code>) {
        self.input_failures.lock().unwrap().extend(codes);
    }

    /// `StartProcess` requests received, in order.
    pub fn started_processes(&self) -> Vec<pb::StartProcessRequest> {
        self.started.lock().unwrap().clone()
    }

    /// The user process `pid` ran as: the `user` it was started with, the
    /// `-u` user of a `sudo` command line (root without one), or else the
    /// agent's own user ([`MockState::agent_user`]).
    pub fn process_user(&self, pid: u32) -> Option<String> {
        self.procs.lock().unwrap().get(&pid).map(|p| p.user.clone())
    }

    /// The user the mock agent runs as: `root` when `run_as_mode` is
    /// `root`, else [`MOCK_AGENT_USER`]. Unnamed processes and file writes
    /// run as it.
    pub fn agent_user(&self) -> String {
        match self.run_as_mode.lock().unwrap().as_deref() {
            Some("root") => "root".into(),
            _ => MOCK_AGENT_USER.into(),
        }
    }

    /// Who `cfg` runs as, and what runs: a `sudo` command line is unwrapped
    /// to its program. An agent that reports `none` has no `sudo` to use.
    fn effective_user(
        &self,
        cfg: &pb::ProcessConfig,
    ) -> Result<(String, pb::ProcessConfig), Status> {
        if cfg.command.rsplit('/').next() == Some("sudo") {
            if self.run_as_mode.lock().unwrap().as_deref() == Some("none") {
                return Err(Status::permission_denied(
                    "the driver runs as \"cua\" and cannot switch users: no sudo",
                ));
            }
            let (user, at) = sudo_target(&cfg.args);
            check_run_as(&user)?;
            let run = pb::ProcessConfig {
                command: cfg.args.get(at).cloned().unwrap_or_default(),
                args: cfg.args.get(at + 1..).unwrap_or_default().to_vec(),
                ..cfg.clone()
            };
            return Ok((user, run));
        }
        let user = if cfg.user.is_empty() {
            self.agent_user()
        } else {
            cfg.user.clone()
        };
        Ok((user, cfg.clone()))
    }

    /// `cp src dst` as `user`: a new file belongs to who copied it, an
    /// existing one keeps its owner. False when `src` does not exist.
    fn copy_as(&self, src: &str, dst: String, user: String) -> bool {
        let Some(data) = self.files.lock().unwrap().get(src).cloned() else {
            return false;
        };
        self.files.lock().unwrap().insert(dst.clone(), data);
        self.file_attrs
            .lock()
            .unwrap()
            .entry(dst)
            .or_insert_with(|| FileAttrs {
                owner: user,
                ..Default::default()
            });
        true
    }

    /// The pid of the newest process started.
    pub fn last_pid(&self) -> Option<u32> {
        self.procs.lock().unwrap().keys().max().copied()
    }

    /// How the process `pid` ended, or `None` while it runs.
    pub fn process_end(&self, pid: u32) -> Option<pb::ProcessEnd> {
        self.procs
            .lock()
            .unwrap()
            .get(&pid)
            .and_then(|p| p.end.clone())
    }

    /// Signals delivered by `SignalProcess` as `(pid, signal number,
    /// whole process group)`.
    pub fn signals(&self) -> Vec<(u32, i32, bool)> {
        self.signalled.lock().unwrap().clone()
    }

    /// Session bundles committed through `TeleportService.ImportSession`
    /// and not wiped since.
    pub fn teleport_imports(&self) -> Vec<TeleportImport> {
        self.teleport_imports.lock().unwrap().clone()
    }

    /// From now on the first `ImportSession` call at each offset fails with
    /// `Unavailable` and takes nothing, as over a link that keeps dropping.
    pub fn interrupt_every_teleport_chunk_once(&self) {
        *self.teleport_interruptions.lock().unwrap() = Some(HashSet::new());
    }

    /// `TeleportService.WipeImport` requests received, in order.
    pub fn teleport_wipes(&self) -> Vec<pb::WipeImportRequest> {
        self.teleport_wipes.lock().unwrap().clone()
    }

    /// Forgets every import, as the target's own expiry would.
    pub fn expire_teleport_imports(&self) {
        self.teleport_imports.lock().unwrap().clear();
    }

    /// Stored file content.
    pub fn file(&self, path: &str) -> Option<Vec<u8>> {
        self.files.lock().unwrap().get(path).cloned()
    }

    #[cfg(unix)]
    /// Gives the mock a bulk lane whose disk is `path` (created, sized and
    /// written with a header the way a guest does). Capabilities then
    /// advertise it and `ReadFile` / `UploadChunk` honour `bulk_slot`.
    pub fn enable_bulk(&self, path: &std::path::Path) {
        let f = std::fs::File::create(path).expect("create the bulk disk");
        f.set_len(cua_proto::bulk::DISK_BYTES)
            .expect("size the bulk disk");
        *self.bulk.lock().unwrap() = Some(path.to_path_buf());
    }

    #[cfg(unix)]
    /// The bulk disk's header, written first if the disk is blank.
    fn bulk_header(&self) -> Option<cua_proto::bulk::Header> {
        use cua_proto::bulk::{HEADER_BYTES, Header};
        use std::os::unix::fs::FileExt;
        let path = self.bulk.lock().unwrap().clone()?;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .ok()?;
        let mut block = vec![0u8; HEADER_BYTES];
        f.read_exact_at(&mut block, 0).ok()?;
        Header::decode(&block).or_else(|| {
            let h = Header::new(rand::random());
            f.write_all_at(&h.encode(), 0).ok()?;
            Some(h)
        })
    }

    #[cfg(unix)]
    /// Stages `data[offset..offset+length]` in slot `slot - 1`.
    fn bulk_stage(
        &self,
        slot: u32,
        offset: u64,
        length: u64,
        data: &[u8],
    ) -> Result<(u64, String), Status> {
        use std::os::unix::fs::FileExt;
        let h = self
            .bulk_header()
            .ok_or_else(|| Status::failed_precondition("this guest has no bulk lane"))?;
        if slot == 0 || slot > h.slots || length == 0 || length > h.slot_bytes {
            return Err(Status::invalid_argument("bulk slot or length"));
        }
        let start = (offset as usize).min(data.len());
        let end = (start + length as usize).min(data.len());
        let path = self.bulk.lock().unwrap().clone().unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.write_all_at(&data[start..end], h.slot_offset(slot - 1))
            .unwrap();
        Ok((
            (end - start) as u64,
            hex::encode(Sha256::digest(&data[start..end])),
        ))
    }

    #[cfg(unix)]
    /// The `len` bytes of slot `slot - 1`.
    fn bulk_fetch(&self, slot: u32, len: u64) -> Result<Vec<u8>, Status> {
        use std::os::unix::fs::FileExt;
        let h = self
            .bulk_header()
            .ok_or_else(|| Status::failed_precondition("this guest has no bulk lane"))?;
        if slot == 0 || slot > h.slots || len > h.slot_bytes {
            return Err(Status::invalid_argument("bulk slot or length"));
        }
        let path = self.bulk.lock().unwrap().clone().unwrap();
        let f = std::fs::File::open(path).unwrap();
        let mut buf = vec![0u8; len as usize];
        f.read_exact_at(&mut buf, h.slot_offset(slot - 1)).unwrap();
        Ok(buf)
    }

    #[cfg(not(unix))]
    fn bulk_header(&self) -> Option<cua_proto::bulk::Header> {
        None
    }

    #[cfg(not(unix))]
    fn bulk_stage(&self, _: u32, _: u64, _: u64, _: &[u8]) -> Result<(u64, String), Status> {
        Err(Status::failed_precondition("this guest has no bulk lane"))
    }

    #[cfg(not(unix))]
    fn bulk_fetch(&self, _: u32, _: u64) -> Result<Vec<u8>, Status> {
        Err(Status::failed_precondition("this guest has no bulk lane"))
    }

    /// Puts a file.
    pub fn put_file(&self, path: &str, data: Vec<u8>) {
        self.files.lock().unwrap().insert(path.into(), data);
        self.file_attrs.lock().unwrap().remove(path);
        self.kernel_files.lock().unwrap().remove(path);
    }

    /// Puts a file like those of `/proc`: its size reads as 0 and a read
    /// from an offset finds nothing, or fails when `refuses_seek`.
    pub fn put_kernel_file(&self, path: &str, data: Vec<u8>, refuses_seek: bool) {
        self.put_file(path, data);
        self.kernel_files
            .lock()
            .unwrap()
            .insert(path.into(), refuses_seek);
    }

    /// Owner the mock recorded for a file (`None` for one put with
    /// [`MockState::put_file`]).
    pub fn file_owner(&self, path: &str) -> Option<String> {
        self.file_attrs
            .lock()
            .unwrap()
            .get(path)
            .map(|a| a.owner.clone())
    }

    /// Writes a file as a write header says: `run_as` becomes its owner
    /// and `metadata` its attributes in the header's namespace.
    fn write_as(&self, header: &pb::WriteFileHeader, data: Vec<u8>) -> Result<(), Status> {
        check_run_as(&header.run_as)?;
        let namespace = mock_namespace(&header.xattr_namespace)?;
        for (k, v) in &header.metadata {
            if k.is_empty() || k.len() > 128 || v.len() > 1024 || header.metadata.len() > 32 {
                return Err(Status::invalid_argument("metadata outside the limits"));
            }
        }
        // Like the real server: append adds to the file (the digest covers
        // the bytes of this write), create-new refuses an existing file.
        let existing = self.files.lock().unwrap().get(&header.path).cloned();
        let data = match (pb::WriteMode::try_from(header.mode), existing) {
            (Ok(pb::WriteMode::Append), Some(mut before)) => {
                before.extend_from_slice(&data);
                before
            }
            (Ok(pb::WriteMode::CreateNew), Some(_)) => {
                return Err(fs_err(
                    pb::ErrorReason::PathExists,
                    tonic::Code::AlreadyExists,
                    "exists",
                    &[],
                ));
            }
            _ => data,
        };
        self.put_file(&header.path, data);
        let mut attrs = FileAttrs {
            owner: if header.run_as.is_empty() {
                self.agent_user()
            } else {
                header.run_as.clone()
            },
            ..Default::default()
        };
        if !header.metadata.is_empty() {
            attrs
                .metadata
                .insert(namespace, header.metadata.clone().into_iter().collect());
        }
        self.file_attrs
            .lock()
            .unwrap()
            .insert(header.path.clone(), attrs);
        Ok(())
    }

    /// An entry for `path` with the owner and attributes the mock recorded.
    fn entry_for(&self, path: &str, size: u64, namespace: &str) -> pb::EntryInfo {
        let made_up = self.kernel_files.lock().unwrap().contains_key(path);
        let mut e = entry(path, if made_up { 0 } else { size });
        if let Some(attrs) = self.file_attrs.lock().unwrap().get(path) {
            e.owner = attrs.owner.clone();
            e.metadata = attrs.metadata.get(namespace).cloned().unwrap_or_default();
        } else {
            e.owner = self.agent_user();
        }
        e
    }

    /// Whether `path` is a directory: made with `MakeDir`, or the parent
    /// of a stored file.
    pub fn is_dir(&self, path: &str) -> bool {
        let path = path.trim_end_matches('/');
        if self.dirs.lock().unwrap().contains(path) {
            return true;
        }
        let prefix = format!("{path}/");
        self.files
            .lock()
            .unwrap()
            .keys()
            .any(|p| p.starts_with(&prefix))
            || self
                .dirs
                .lock()
                .unwrap()
                .iter()
                .any(|d| d.starts_with(&prefix))
    }

    /// Every stored file (path, content).
    pub fn files(&self) -> Vec<(String, Vec<u8>)> {
        self.files
            .lock()
            .unwrap()
            .iter()
            .map(|(p, d)| (p.clone(), d.clone()))
            .collect()
    }

    /// Sets the report `Diagnose` streams (one `check` event per check, then
    /// the report) and `DiagnoseOnce` returns.
    pub fn set_diagnose_report(&self, report: pb::DiagnoseReport) {
        *self.diagnose_report.lock().unwrap() = Some(report);
    }

    /// Replaces the window list (the default is [`default_windows`]).
    pub fn set_windows(&self, windows: Vec<pb::WindowInfo>) {
        *self.windows.lock().unwrap() = windows;
    }

    /// Current windows.
    pub fn windows(&self) -> Vec<pb::WindowInfo> {
        self.windows.lock().unwrap().clone()
    }

    /// `/tunnel` WebSocket attaches so far.
    pub fn tunnel_attaches(&self) -> Vec<TunnelAttach> {
        self.tunnel_attaches.lock().unwrap().clone()
    }

    /// Ids of the tunnel forwards still open.
    pub fn open_forwards(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .forwards
            .lock()
            .unwrap()
            .values()
            .map(|f| f.id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// Offers `info` as the presence datagram channel in every later
    /// `Join` (its endpoint need not exist: a client that cannot reach it
    /// is the case under test).
    pub fn offer_presence_datagrams(&self, info: pb::PresenceDatagrams) {
        *self.presence_datagrams.lock().unwrap() = Some(info);
    }

    /// Also report `names` as supported features in `GetCapabilities`.
    pub fn advertise(&self, names: &[&str]) {
        self.extra_features
            .lock()
            .unwrap()
            .extend(names.iter().map(|n| n.to_string()));
    }

    /// Stop advertising features [`Self::advertise`] added (a driver that
    /// predates them).
    pub fn unadvertise(&self, names: &[&str]) {
        self.extra_features
            .lock()
            .unwrap()
            .retain(|f| !names.contains(&f.as_str()));
    }

    /// Also report `name` as unsupported, saying `limitation` (cua-spacesd
    /// with `share_desktop` off reports its desktop features so).
    pub fn withhold(&self, name: &str, limitation: &str) {
        self.withheld_features
            .lock()
            .unwrap()
            .push((name.to_string(), limitation.to_string()));
    }

    /// Report `version` as this mock's cua-spacesd version.
    pub fn set_version(&self, version: &str) {
        *self.version.lock().unwrap() = Some(version.to_string());
    }

    /// Report `key` as this mock guest's sealed-delivery public key (S1);
    /// a real one is 32 bytes.
    pub fn set_machine_seal_public_key(&self, key: impl Into<Vec<u8>>) {
        *self.machine_seal_public_key.lock().unwrap() = key.into();
    }

    /// Report `id` as who this mock guest is for sealed calls.
    pub fn set_machine_seal_guest_id(&self, id: &str) {
        *self.machine_seal_guest_id.lock().unwrap() = id.to_string();
    }

    /// Report no sealed-delivery key again (an older guest).
    pub fn clear_machine_seal_public_key(&self) {
        self.machine_seal_public_key.lock().unwrap().clear();
    }

    /// Answers `DriverService` tool calls with `driver` (without one they
    /// are UNIMPLEMENTED).
    pub fn set_driver(&self, driver: MockDriver) {
        *self.driver.lock().unwrap() = Some(driver);
    }

    fn drive(&self, call: MockDriverCall) -> Result<Vec<u8>, Status> {
        let driver = self.driver.lock().unwrap().clone();
        driver.ok_or_else(|| Status::unimplemented("mock has no driver"))?(call)
    }
}

/// A mock window.
pub fn mock_window(
    id: &str,
    title: &str,
    app: &str,
    bounds: (f64, f64, f64, f64),
) -> pb::WindowInfo {
    pb::WindowInfo {
        r#ref: Some(pb::WindowRef {
            id: id.into(),
            epoch: 1,
        }),
        title: title.into(),
        app: Some(pb::AppInfo {
            name: app.into(),
            app_id: format!("mock.{}", app.to_ascii_lowercase()),
            pid: 4000,
        }),
        bounds: Some(pb::Rect {
            x: bounds.0,
            y: bounds.1,
            width: bounds.2,
            height: bounds.3,
        }),
        display_id: "primary".into(),
        state: pb::WindowState::Normal as i32,
        kind: pb::WindowKind::Standard as i32,
        focused: false,
        on_screen: true,
        z_order: 0,
    }
}

/// The mock's initial windows: a focused terminal and an editor.
pub fn default_windows() -> Vec<pb::WindowInfo> {
    let mut term = mock_window("w1", "Terminal", "Terminal", (100.0, 50.0, 800.0, 600.0));
    term.focused = true;
    vec![
        term,
        mock_window(
            "w2",
            "notes.txt - Editor",
            "Editor",
            (300.0, 200.0, 640.0, 480.0),
        ),
    ]
}

/// A running mock server.
pub struct MockServer {
    /// Bound address.
    pub addr: SocketAddr,
    /// State.
    pub state: Arc<MockState>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

impl MockServer {
    /// Starts a mock on 127.0.0.1:0.
    pub async fn start(auth: MockAuth) -> Self {
        let state = Arc::new(MockState {
            auth,
            next_pid: AtomicU32::new(1000),
            windows: Mutex::new(default_windows()),
            // Like the Linux images' agent: it switches users itself.
            run_as_mode: Mutex::new(Some("capabilities".into())),
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let svc = Svc(state.clone());
        let (tx, rx) = oneshot::channel();
        let layer_state = state.clone();
        // A front on the same port: `/tunnel` WebSocket upgrades are served
        // here, everything else goes to tonic.
        let (conn_tx, conn_rx) = mpsc::channel::<std::io::Result<TcpStream>>(64);
        let front_state = state.clone();
        tokio::spawn(async move {
            loop {
                let stream = tokio::select! {
                    r = listener.accept() => match r {
                        Ok((s, _)) => s,
                        Err(_) => return,
                    },
                    _ = conn_tx.closed() => return,
                };
                // Small replies must not wait for the peer's delayed ACK (a
                // 40 ms stall per streamed RPC on Linux loopback).
                let _ = stream.set_nodelay(true);
                let conn_tx = conn_tx.clone();
                let state = front_state.clone();
                tokio::spawn(async move {
                    if is_tunnel_upgrade(&stream).await {
                        serve_tunnel(stream, state).await;
                    } else {
                        let _ = conn_tx.send(Ok(stream)).await;
                    }
                });
            }
        });
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .accept_http1(true)
                .layer(tonic_web::GrpcWebLayer::new())
                .layer(tower::layer::layer_fn(move |inner| AuthLayer {
                    inner,
                    state: layer_state.clone(),
                }))
                .add_service(SystemServiceServer::new(svc.clone()))
                .add_service(
                    ProcessServiceServer::new(svc.clone())
                        .max_decoding_message_size(64 << 20)
                        .max_encoding_message_size(64 << 20),
                )
                .add_service(
                    FilesystemServiceServer::new(svc.clone())
                        .max_decoding_message_size(64 << 20)
                        .max_encoding_message_size(64 << 20),
                )
                .add_service(AgentRunsServiceServer::new(svc.clone()))
                .add_service(ComputerServiceServer::new(svc.clone()))
                .add_service(WindowsServiceServer::new(svc.clone()))
                .add_service(AccessibilityServiceServer::new(svc.clone()))
                .add_service(StreamServiceServer::new(svc.clone()))
                .add_service(PresenceServiceServer::new(svc.clone()))
                .add_service(TunnelServiceServer::new(svc.clone()))
                .add_service(DriverServiceServer::new(svc.clone()))
                .add_service(
                    TeleportServiceServer::new(svc)
                        .max_decoding_message_size(64 << 20)
                        .max_encoding_message_size(64 << 20),
                )
                .serve_with_incoming_shutdown(ReceiverStream::new(conn_rx), async {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });
        Self {
            addr,
            state,
            shutdown: Some(tx),
        }
    }

    /// `http://127.0.0.1:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

#[derive(Clone)]
struct AuthLayer<S> {
    inner: S,
    state: Arc<MockState>,
}

impl<S> tower::Service<Request<Body>> for AuthLayer<S>
where
    S: tower::Service<Request<Body>, Response = Response<Body>> + Clone + Send + 'static,
    S::Future: Send,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Body>, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        let state = self.state.clone();
        let is_web =
            req.headers().get("x-grpc-web").is_some() || req.version() == http::Version::HTTP_11;
        if is_web {
            state
                .observed
                .grpc_web_requests
                .fetch_add(1, Ordering::Relaxed);
        } else {
            state.observed.grpc_requests.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(p) = req.headers().get(cua_proto::metadata::PRINCIPAL_BIN) {
            use base64::Engine;
            use prost::Message;
            let raw = p.to_str().unwrap_or_default().trim_end_matches('=');
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(raw) {
                *state.observed.principal.lock().unwrap() = pb::Principal::decode(&bytes[..]).ok();
            }
        }
        let headers = req.headers().clone();
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let mut denied: Option<Status> = None;
        let mut env_auth = header("authorization");
        let prefix = state
            .auth
            .gateway
            .as_ref()
            .map(|g| g.prefix.clone())
            .or_else(|| state.auth.prefix.clone());
        if let Some(prefix) = prefix {
            let path = req.uri().path().to_string();
            match path.strip_prefix(&prefix) {
                Some(rest) if rest.starts_with('/') => {
                    let mut parts = req.uri().clone().into_parts();
                    parts.path_and_query = Some(rest.parse().unwrap());
                    *req.uri_mut() = http::Uri::from_parts(parts).unwrap();
                }
                _ => denied = Some(Status::not_found(format!("no route {path}"))),
            }
        }
        if let Some(gw) = &state.auth.gateway {
            if header("authorization").as_deref() != Some(&format!("Bearer {}", gw.bearer)) {
                denied = Some(Status::unauthenticated("gateway bearer"));
            }
            env_auth = header(crate::transport::ENV_TOKEN_HEADER);
        }
        if let Some(t) = &state.auth.token
            && env_auth.as_deref() != Some(&format!("Bearer {t}"))
        {
            denied = Some(Status::unauthenticated("bad token"));
        }
        if let Some(status) = denied {
            return Box::pin(async move { Ok(status.into_http()) });
        }
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move { inner.call(req).await })
    }
}

#[derive(Clone)]
struct Svc(Arc<MockState>);

fn fs_err(
    reason: pb::ErrorReason,
    code: tonic::Code,
    msg: &str,
    meta: &[(&str, String)],
) -> Status {
    status_with_reason(
        code,
        reason,
        msg,
        meta.iter().map(|(k, v)| (k.to_string(), v.clone())),
    )
}

fn dir_entry(path: &str) -> pb::EntryInfo {
    pb::EntryInfo {
        r#type: pb::FileType::Directory as i32,
        mode: 0o755,
        ..entry(path, 0)
    }
}

fn entry(path: &str, size: u64) -> pb::EntryInfo {
    pb::EntryInfo {
        name: path.rsplit('/').next().unwrap_or_default().into(),
        path: path.into(),
        r#type: pb::FileType::File as i32,
        size,
        mode: 0o644,
        ..Default::default()
    }
}

fn dur(d: &Option<pbjson_types::Duration>, default: Duration) -> Duration {
    d.as_ref()
        .map(|d| Duration::new(d.seconds.max(0) as u64, d.nanos.max(0) as u32))
        .filter(|d| !d.is_zero())
        .unwrap_or(default)
}

#[tonic::async_trait]
impl SystemService for Svc {
    async fn get_capabilities(
        &self,
        _: tonic::Request<pb::GetCapabilitiesRequest>,
    ) -> Result<tonic::Response<pb::GetCapabilitiesResponse>, Status> {
        if self.0.refuse_capabilities.load(Ordering::Relaxed) {
            return Err(Status::unimplemented("not a spacesd"));
        }
        let run_as_mode = self.0.run_as_mode.lock().unwrap().clone();
        Ok(tonic::Response::new(pb::GetCapabilitiesResponse {
            version: self
                .0
                .version
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "0.0.0-mock".into()),
            protocol_version: cua_proto::ENV_PROTOCOL_VERSION,
            protocol_revision: cua_proto::ENV_PROTOCOL_REVISION,
            os: self
                .0
                .os
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(Some(pb::OperatingSystem {
                    family: pb::OsFamily::Linux as i32,
                    name: "MockOS".into(),
                    version: "1".into(),
                    kernel: "mock".into(),
                    pretty_name: "MockOS 1.0.3 LTS".into(),
                })),
            runtime: pb::Runtime::Container as i32,
            features: vec![
                pb::Feature {
                    name: "pty".into(),
                    supported: true,
                    ..Default::default()
                },
                // `run_as` and extended-attribute metadata on file calls
                // (the mock models both; see `MOCK_USERS`).
                pb::Feature {
                    name: "fs.run_as".into(),
                    supported: !self.0.older_files.load(Ordering::Relaxed),
                    limitation: if self.0.older_files.load(Ordering::Relaxed) {
                        "mock: an older spacesd".into()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                },
                // How the mock agent switches users (see `run_as_mode`).
                pb::Feature {
                    name: "process.run_as".into(),
                    supported: run_as_mode.as_deref().is_some_and(|m| m != "none"),
                    attributes: run_as_mode
                        .clone()
                        .map(|m| [("mode".to_owned(), m)].into())
                        .unwrap_or_default(),
                    ..Default::default()
                },
                pb::Feature {
                    name: "fs.xattr".into(),
                    supported: !self.0.older_files.load(Ordering::Relaxed),
                    limitation: if self.0.older_files.load(Ordering::Relaxed) {
                        "mock: an older spacesd".into()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                },
                pb::Feature {
                    name: "a11y".into(),
                    supported: false,
                    limitation: "mock has no accessibility".into(),
                    ..Default::default()
                },
            ]
            .into_iter()
            .chain(
                self.0
                    .extra_features
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|n| pb::Feature {
                        name: n.clone(),
                        supported: true,
                        ..Default::default()
                    }),
            )
            .chain(
                self.0
                    .withheld_features
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(n, why)| pb::Feature {
                        name: n.clone(),
                        supported: false,
                        limitation: why.clone(),
                        ..Default::default()
                    }),
            )
            .collect(),
            hostname: "mock".into(),
            initialized: self.0.initialized.load(Ordering::Acquire),
            limits: Some(pb::Limits {
                max_chunk_bytes: 4 << 20,
                max_message_bytes: 8 << 20,
                preferred_chunk_bytes: 1 << 20,
                default_scrollback_bytes: 1 << 20,
            }),
            machine_seal_public_key: self.0.machine_seal_public_key.lock().unwrap().clone(),
            machine_seal_guest_id: self.0.machine_seal_guest_id.lock().unwrap().clone(),
            bulk: self.0.bulk_header().map(|h| pb::BulkLane {
                id: h.id.to_vec(),
                slots: h.slots,
                slot_bytes: h.slot_bytes,
                data_offset: h.data_offset,
            }),
            ..Default::default()
        }))
    }

    async fn init(
        &self,
        req: tonic::Request<pb::InitRequest>,
    ) -> Result<tonic::Response<pb::InitResponse>, Status> {
        let body = req.into_inner();
        self.0.observed.inits.lock().unwrap().push(body.clone());
        let gate = self.0.init_gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.await;
        }
        if self.0.track_initialized.load(Ordering::Acquire) {
            self.0.initialized.store(true, Ordering::Release);
        }
        Ok(tonic::Response::new(pb::InitResponse {
            new_machine: body.new_machine,
            ..Default::default()
        }))
    }

    async fn health(
        &self,
        _: tonic::Request<pb::HealthRequest>,
    ) -> Result<tonic::Response<pb::HealthResponse>, Status> {
        let components: Vec<pb::ComponentHealth> = self
            .0
            .desktop_health
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect();
        let status = components
            .iter()
            .map(|c| c.status)
            .max()
            .unwrap_or(pb::HealthStatus::Serving as i32);
        Ok(tonic::Response::new(pb::HealthResponse {
            status,
            components,
            ..Default::default()
        }))
    }

    async fn metrics(
        &self,
        _: tonic::Request<pb::MetricsRequest>,
    ) -> Result<tonic::Response<pb::MetricsResponse>, Status> {
        // A 4-core guest at 12.5% with a 4 GiB memory and a 32 GiB disk, both
        // its own.
        Ok(tonic::Response::new(pb::MetricsResponse {
            cpu_count: 4,
            cpu_percent: 12.5,
            load_average_1m: 0.75,
            memory_total_bytes: 4 << 30,
            memory_used_bytes: 1_610_612_736,
            memory_limited: true,
            disk_total_bytes: 32 << 30,
            disk_used_bytes: 9_663_676_416,
            disk_limited: true,
            ..Default::default()
        }))
    }

    async fn shutdown(
        &self,
        _: tonic::Request<pb::ShutdownRequest>,
    ) -> Result<tonic::Response<pb::ShutdownResponse>, Status> {
        Err(Status::unimplemented("mock"))
    }

    type DiagnoseStream = Stream<pb::DiagnoseResponse>;

    async fn diagnose(
        &self,
        _: tonic::Request<pb::DiagnoseRequest>,
    ) -> Result<tonic::Response<Self::DiagnoseStream>, Status> {
        let report = self.mock_report()?;
        let mut events: Vec<Result<pb::DiagnoseResponse, Status>> = Vec::new();
        for check in &report.checks {
            events.push(Ok(pb::DiagnoseResponse {
                event: Some(pb::diagnose_response::Event::Started(
                    pb::DiagnoseCheckStarted {
                        id: check.id.clone(),
                        group: check.group.clone(),
                    },
                )),
            }));
            events.push(Ok(pb::DiagnoseResponse {
                event: Some(pb::diagnose_response::Event::Check(check.clone())),
            }));
        }
        events.push(Ok(pb::DiagnoseResponse {
            event: Some(pb::diagnose_response::Event::Report(report)),
        }));
        Ok(tonic::Response::new(Box::pin(futures_util::stream::iter(
            events,
        ))))
    }

    async fn diagnose_once(
        &self,
        _: tonic::Request<pb::DiagnoseOnceRequest>,
    ) -> Result<tonic::Response<pb::DiagnoseOnceResponse>, Status> {
        Ok(tonic::Response::new(pb::DiagnoseOnceResponse {
            report: Some(self.mock_report()?),
        }))
    }

    async fn create_viewer_ticket(
        &self,
        req: tonic::Request<pb::CreateViewerTicketRequest>,
    ) -> Result<tonic::Response<pb::CreateViewerTicketResponse>, Status> {
        let req = req.into_inner();
        let ttl = dur(&req.ttl, Duration::from_secs(3600));
        let ticket = format!("mock-viewer.{}", ttl.as_secs());
        let expires = std::time::SystemTime::now() + ttl;
        let since = expires
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Ok(tonic::Response::new(pb::CreateViewerTicketResponse {
            viewer_path: format!("{}/#ticket={ticket}", cua_proto::metadata::VIEWER_PATH),
            ticket,
            expires_at: Some(pbjson_types::Timestamp {
                seconds: since.as_secs() as i64,
                nanos: since.subsec_nanos() as i32,
            }),
            files_root: match req.files_root.as_str() {
                "" => String::new(),
                "~" => "/home/mock".into(),
                other => other.into(),
            },
        }))
    }

    async fn attach_relay(
        &self,
        req: tonic::Request<pb::AttachRelayRequest>,
    ) -> Result<tonic::Response<pb::AttachRelayResponse>, Status> {
        let req = req.into_inner();
        let machine_id = req.machine_id.clone();
        *self.0.relay_attached.lock().unwrap() = Some(req);
        Ok(tonic::Response::new(pb::AttachRelayResponse { machine_id }))
    }

    async fn detach_relay(
        &self,
        _: tonic::Request<pb::DetachRelayRequest>,
    ) -> Result<tonic::Response<pb::DetachRelayResponse>, Status> {
        let detached = self.0.relay_attached.lock().unwrap().take().is_some();
        Ok(tonic::Response::new(pb::DetachRelayResponse { detached }))
    }
}

impl Svc {
    fn mock_report(&self) -> Result<pb::DiagnoseReport, Status> {
        self.0
            .diagnose_report
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Status::failed_precondition("mock: no diagnose report set"))
    }
}

// ---------------------------------------------------------------- processes

enum Script {
    Echo(String),
    /// `printf %s WORD`: the word without its quotes and no newline;
    /// `$HOME` is the home of the user it runs as (`/home/cua`, `/root`).
    Printf(String),
    Fail(i32),
    Ticker(u32, u64),
    Cat,
    Sleep(u64),
    Cp(String, String),
    Rm(Vec<String>, bool),
    Test(String),
    /// `mkdir -p DIR...` (after an optional `umask NNN;`): the folders.
    Mkdir(Vec<String>),
    /// What the test's [`ScriptHandler`] said.
    Answered(i32, Vec<u8>, Vec<u8>),
    Unknown(String),
}

/// Runs a test's code that may block. A blocked worker keeps the task it was to
/// run next from the other workers: when that is the connection's, every call
/// on the connection waits for the one that blocks.
fn may_block<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::current().runtime_flavor() {
        // There is no other worker to take over, and `block_in_place` panics.
        RuntimeFlavor::CurrentThread => f(),
        _ => tokio::task::block_in_place(f),
    }
}

/// `whoami`, `id -un` and `id -u` answer for `user`.
fn parse_script(cfg: &pb::ProcessConfig, user: &str) -> Script {
    let shell = cfg.command.ends_with("sh") || cfg.command.ends_with("bash");
    // `sh -c 'umask 000; exec "$@"' sh PROGRAM ARGS...`: the program after
    // the shell's own name is what runs.
    if shell
        && cfg.args.first().is_some_and(|a| a == "-c")
        && cfg
            .args
            .get(1)
            .is_some_and(|s| s.trim_end().ends_with("exec \"$@\""))
        && cfg.args.len() > 3
    {
        let inner = pb::ProcessConfig {
            command: cfg.args[3].clone(),
            args: cfg.args[4..].to_vec(),
            ..cfg.clone()
        };
        return parse_script(&inner, user);
    }
    let mut words: Vec<String> = if shell
        && cfg
            .args
            .first()
            .map(|a| a.starts_with('-'))
            .unwrap_or(false)
    {
        // `sh -c LINE`, `bash -l -c LINE`: the line follows the last flag.
        cfg.args
            .iter()
            .find(|a| !a.starts_with('-'))
            .map(|l| l.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default()
    } else {
        std::iter::once(cfg.command.clone())
            .chain(cfg.args.iter().cloned())
            .collect()
    };
    // `umask 077; CMD ...`: the mode is not modelled, the command runs.
    if words.first().is_some_and(|w| w == "umask") && words.get(1).is_some_and(|w| w.ends_with(';'))
    {
        words.drain(..2);
    }
    if words.is_empty() {
        return Script::Unknown(String::new());
    }
    let prog = words.remove(0);
    let num = |i: usize, d: u64| words.get(i).and_then(|w| w.parse().ok()).unwrap_or(d);
    match prog.rsplit('/').next().unwrap_or_default() {
        "echo" => Script::Echo(words.join(" ")),
        "printf" if words.len() == 2 && words[0] == "%s" => Script::Printf(
            words[1]
                .trim_matches(|c| c == '"' || c == '\'')
                .replace("$HOME", &home_of(user)),
        ),
        "whoami" if words.is_empty() => Script::Echo(user.into()),
        "id" if words == ["-un"] => Script::Echo(user.into()),
        "id" if words == ["-u"] => Script::Echo(uid_of(user).to_string()),
        "fail" | "exit" => Script::Fail(num(0, if prog == "exit" { 0 } else { 1 }) as i32),
        "ticker" => Script::Ticker(num(0, 3) as u32, num(1, 10)),
        "cat" => Script::Cat,
        "sleep" => Script::Sleep(num(0, 10)),
        "cp" if words.len() == 2 => Script::Cp(words[0].clone(), words[1].clone()),
        "rm" => Script::Rm(
            words
                .iter()
                .filter(|w| !w.starts_with('-'))
                .cloned()
                .collect(),
            words.iter().any(|w| w.starts_with('-') && w.contains('f')),
        ),
        "test" if words.len() == 2 && (words[0] == "-f" || words[0] == "-e") => {
            Script::Test(words[1].clone())
        }
        "mkdir"
            if words.first().is_some_and(|w| w == "-p")
                && !words.iter().any(|w| w.contains("&&") || w.contains(';')) =>
        {
            Script::Mkdir(
                words[1..]
                    .iter()
                    .map(|w| w.trim_matches('\'').to_string())
                    .collect(),
            )
        }
        other => Script::Unknown(other.into()),
    }
}

impl Svc {
    fn emit(&self, pid: u32, kind: u8, data: Vec<u8>) {
        let mut procs = self.0.procs.lock().unwrap();
        if let Some(p) = procs.get_mut(&pid) {
            let size = match self.0.output_chunk.load(Ordering::Relaxed) {
                0 => data.len().max(1),
                n => n,
            };
            for chunk in data.chunks(size) {
                p.output.push((p.end_offset, kind, chunk.to_vec()));
                p.end_offset += chunk.len() as u64;
            }
            // Enforce the scrollback ring.
            while p.output.len() > 1 && p.end_offset - p.output[0].0 > p.scrollback {
                p.output.remove(0);
            }
            p.changed.notify_waiters();
        }
    }

    fn finish(&self, pid: u32, code: Option<i32>, timed_out: bool, error: String) {
        self.finish_with(pid, code, timed_out, error, pb::Signal::Kill as i32);
    }

    fn finish_with(&self, pid: u32, code: Option<i32>, timed_out: bool, error: String, sig: i32) {
        let mut procs = self.0.procs.lock().unwrap();
        if let Some(p) = procs.get_mut(&pid)
            && p.end.is_none()
        {
            let killed = code.is_none() && error.is_empty();
            p.end = Some(pb::ProcessEnd {
                exit_code: code,
                signal: if killed { sig } else { 0 },
                timed_out,
                error,
                ended_at: None,
                lost: false,
                signal_number: if killed { 9 } else { 0 },
                signal_name: if killed { "KILL".into() } else { String::new() },
            });
            p.stdin = None;
            p.changed.notify_waiters();
        }
    }

    fn find(&self, sel: &Option<pb::ProcessSelector>) -> Result<u32, Status> {
        let procs = self.0.procs.lock().unwrap();
        let found = match sel.as_ref().and_then(|s| s.selector.clone()) {
            Some(pb::process_selector::Selector::Pid(pid)) => {
                procs.contains_key(&pid).then_some(pid)
            }
            Some(pb::process_selector::Selector::Tag(tag)) => {
                procs.values().filter(|p| p.tag == tag).map(|p| p.pid).max()
            }
            None => None,
        };
        found.ok_or_else(|| {
            fs_err(
                pb::ErrorReason::ProcessNotFound,
                tonic::Code::NotFound,
                "no such process",
                &[],
            )
        })
    }

    /// Streams Start, replay from `from`, live output, End, with keepalives.
    fn attach_stream<T: Send + 'static>(
        &self,
        pid: u32,
        from: u64,
        keepalive: Duration,
        kill_on_disconnect: bool,
        wrap: fn(pb::ProcessEvent) -> T,
    ) -> Stream<T> {
        let (tx, rx) = mpsc::channel::<Result<T, Status>>(64);
        let svc = self.clone();
        tokio::spawn(async move {
            // Dropped without `finished` when the client goes away first.
            struct KillGuard(Svc, u32, bool);
            impl Drop for KillGuard {
                fn drop(&mut self) {
                    if self.2 {
                        self.0.finish_with(
                            self.1,
                            None,
                            false,
                            String::new(),
                            pb::Signal::Term as i32,
                        );
                    }
                }
            }
            let mut guard = KillGuard(svc.clone(), pid, kill_on_disconnect);
            let (start, changed) = {
                let procs = svc.0.procs.lock().unwrap();
                let p = &procs[&pid];
                (
                    pb::ProcessStart {
                        pid,
                        tag: p.tag.clone(),
                        started_at: None,
                        scrollback_start_offset: p.scrollback_start(),
                        output_end_offset: p.end_offset,
                        deduplicated: false,
                        request_id: String::new(),
                    },
                    p.changed.clone(),
                )
            };
            let send = |ev| wrap(pb::ProcessEvent { event: Some(ev) });
            if tx
                .send(Ok(send(pb::process_event::Event::Start(start))))
                .await
                .is_err()
            {
                return;
            }
            let mut next = from;
            loop {
                let notified = changed.notified();
                let (chunks, end) = {
                    let procs = svc.0.procs.lock().unwrap();
                    let p = &procs[&pid];
                    let chunks: Vec<_> = p
                        .output
                        .iter()
                        .filter(|(off, _, d)| off + d.len() as u64 > next)
                        .cloned()
                        .collect();
                    (chunks, p.end.clone())
                };
                for (off, kind, mut data) in chunks {
                    let mut off = off;
                    if off < next {
                        data.drain(..(next - off) as usize);
                        off = next;
                    }
                    next = off + data.len() as u64;
                    let output = match kind {
                        0 => pb::process_data::Output::Stdout(data),
                        1 => pb::process_data::Output::Stderr(data),
                        _ => pb::process_data::Output::Pty(data),
                    };
                    let ev = pb::process_event::Event::Data(pb::ProcessData {
                        offset: off,
                        output: Some(output),
                    });
                    if tx.send(Ok(send(ev))).await.is_err() {
                        return;
                    }
                    if svc.0.output_chunk.load(Ordering::Relaxed) > 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
                if let Some(end) = end {
                    guard.2 = false;
                    let _ = tx.send(Ok(send(pb::process_event::Event::End(end)))).await;
                    return;
                }
                tokio::select! {
                    _ = tx.closed() => return,
                    _ = notified => {}
                    _ = tokio::time::sleep(keepalive) => {
                        let ev = pb::process_event::Event::Keepalive(pb::KeepAlive {});
                        if tx.send(Ok(send(ev))).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Box::pin(ReceiverStream::new(rx))
    }
}

#[tonic::async_trait]
impl ProcessService for Svc {
    type StartProcessStream = Stream<pb::StartProcessResponse>;
    type ConnectProcessStream = Stream<pb::ConnectProcessResponse>;

    async fn start_process(
        &self,
        req: tonic::Request<pb::StartProcessRequest>,
    ) -> Result<tonic::Response<Self::StartProcessStream>, Status> {
        let req = req.into_inner();
        self.0.started.lock().unwrap().push(req.clone());
        if self.0.silent_start.load(Ordering::Relaxed) {
            return Ok(tonic::Response::new(Box::pin(
                futures_util::stream::pending(),
            )));
        }
        let cfg = req.config.clone().unwrap_or_default();
        if cfg.command == "sudo" {
            self.0.sudo_runs.fetch_add(1, Ordering::Relaxed);
        } else if !cfg.user.is_empty() && self.0.switch_refused.load(Ordering::Relaxed) {
            return Err(Status::permission_denied(format!(
                "the driver runs as \"cua\" and cannot switch to {:?}",
                cfg.user
            )));
        }
        let (user, run) = self.0.effective_user(&cfg)?;
        let canned = {
            let canned = self.0.canned_output.lock().unwrap();
            canned
                .iter()
                .find(|(text, _)| run.args.iter().any(|a| a.contains(text)))
                .map(|(_, stdout)| Script::Printf(stdout.clone()))
        };
        let handler = self.0.script_handler.lock().unwrap().clone();
        let handled = handler.and_then(|answer| {
            let line = run.args.iter().find(|a| !a.starts_with('-'))?;
            let (code, stdout, stderr) = may_block(|| answer(&self.0, line))?;
            Some(Script::Answered(code, stdout, stderr))
        });
        let script = handled
            .or(canned)
            .unwrap_or_else(|| parse_script(&run, &user));
        let pid = self.0.next_pid.fetch_add(1, Ordering::Relaxed);
        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
        {
            let mut procs = self.0.procs.lock().unwrap();
            if !req.tag.is_empty() && procs.values().any(|p| p.tag == req.tag && p.end.is_none()) {
                return Err(Status::already_exists("tag in use"));
            }
            procs.retain(|_, p| !(p.tag == req.tag && !req.tag.is_empty()));
            procs.insert(
                pid,
                Proc {
                    pid,
                    tag: req.tag.clone(),
                    user: user.clone(),
                    output: vec![],
                    end_offset: 0,
                    scrollback: if req.scrollback_bytes == 0 {
                        1 << 20
                    } else {
                        req.scrollback_bytes
                    },
                    end: None,
                    stdin: req.stdin.then_some(stdin_tx),
                    applied_seq: HashMap::new(),
                    changed: Arc::new(Notify::new()),
                },
            );
        }
        let pty = req.pty.is_some();
        let out_kind = if pty { 2 } else { 0 };
        let timeout = cfg
            .timeout
            .as_ref()
            .map(|_| dur(&cfg.timeout, Duration::MAX));
        let svc = self.clone();
        tokio::spawn(async move {
            let run = async {
                match script {
                    Script::Echo(s) => {
                        svc.emit(pid, out_kind, format!("{s}\n").into_bytes());
                        (Some(0), String::new())
                    }
                    Script::Printf(s) => {
                        svc.emit(pid, out_kind, s.into_bytes());
                        (Some(0), String::new())
                    }
                    Script::Fail(code) => {
                        svc.emit(pid, if pty { 2 } else { 1 }, b"failed\n".to_vec());
                        (Some(code), String::new())
                    }
                    Script::Ticker(n, ms) => {
                        for i in 0..n {
                            svc.emit(pid, out_kind, format!("tick {i}\n").into_bytes());
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                        }
                        (Some(0), String::new())
                    }
                    Script::Cat => {
                        while let Some(Some(chunk)) = stdin_rx.recv().await {
                            svc.emit(pid, out_kind, chunk);
                        }
                        (Some(0), String::new())
                    }
                    Script::Sleep(ms) => {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        (Some(0), String::new())
                    }
                    Script::Cp(src, dst) => {
                        if svc.0.copy_as(&src, dst, user) {
                            (Some(0), String::new())
                        } else {
                            let msg =
                                format!("cp: cannot stat '{src}': No such file or directory\n");
                            svc.emit(pid, if pty { 2 } else { 1 }, msg.into_bytes());
                            (Some(1), String::new())
                        }
                    }
                    Script::Rm(paths, force) => {
                        let mut missing = false;
                        for p in paths {
                            missing |= svc.0.files.lock().unwrap().remove(&p).is_none();
                        }
                        (Some(i32::from(missing && !force)), String::new())
                    }
                    Script::Test(path) => {
                        let exists = svc.0.files.lock().unwrap().contains_key(&path);
                        (Some(i32::from(!exists)), String::new())
                    }
                    Script::Mkdir(paths) => {
                        let mut dirs = svc.0.dirs.lock().unwrap();
                        for p in paths {
                            dirs.insert(p.trim_end_matches('/').to_string());
                        }
                        (Some(0), String::new())
                    }
                    Script::Answered(code, stdout, stderr) => {
                        svc.emit(pid, out_kind, stdout);
                        svc.emit(pid, if pty { 2 } else { 1 }, stderr);
                        (Some(code), String::new())
                    }
                    Script::Unknown(p) => (None, format!("executable not found: {p}")),
                }
            };
            match timeout {
                Some(t) => match tokio::time::timeout(t, run).await {
                    Ok((code, err)) => svc.finish(pid, code, false, err),
                    Err(_) => svc.finish(pid, None, true, String::new()),
                },
                None => {
                    let (code, err) = run.await;
                    svc.finish(pid, code, false, err);
                }
            }
        });
        let keepalive = dur(&req.keepalive_interval, Duration::from_secs(30));
        Ok(tonic::Response::new(self.attach_stream(
            pid,
            0,
            keepalive,
            req.kill_on_disconnect,
            |e| pb::StartProcessResponse { event: Some(e) },
        )))
    }

    async fn connect_process(
        &self,
        req: tonic::Request<pb::ConnectProcessRequest>,
    ) -> Result<tonic::Response<Self::ConnectProcessStream>, Status> {
        let req = req.into_inner();
        let pid = self.find(&req.process)?;
        let from = {
            let procs = self.0.procs.lock().unwrap();
            let p = &procs[&pid];
            match req.replay_from_offset {
                Some(o) => o.max(p.scrollback_start()),
                None => p
                    .end_offset
                    .saturating_sub(req.replay_bytes)
                    .max(p.scrollback_start()),
            }
        };
        let keepalive = dur(&req.keepalive_interval, Duration::from_secs(30));
        Ok(tonic::Response::new(self.attach_stream(
            pid,
            from,
            keepalive,
            false,
            |e| pb::ConnectProcessResponse { event: Some(e) },
        )))
    }

    async fn list_processes(
        &self,
        req: tonic::Request<pb::ListProcessesRequest>,
    ) -> Result<tonic::Response<pb::ListProcessesResponse>, Status> {
        let req = req.into_inner();
        let procs = self.0.procs.lock().unwrap();
        let mut list: Vec<_> = procs
            .values()
            .filter(|p| req.include_exited || p.end.is_none())
            .filter(|p| p.tag.starts_with(&req.tag_prefix))
            .map(|p| pb::ProcessInfo {
                pid: p.pid,
                tag: p.tag.clone(),
                state: if p.end.is_some() {
                    pb::ProcessState::Exited
                } else {
                    pb::ProcessState::Running
                } as i32,
                end: p.end.clone(),
                scrollback_start_offset: p.scrollback_start(),
                output_end_offset: p.end_offset,
                ..Default::default()
            })
            .collect();
        list.sort_by_key(|p| std::cmp::Reverse(p.pid));
        Ok(tonic::Response::new(pb::ListProcessesResponse {
            processes: list,
        }))
    }

    async fn send_input(
        &self,
        req: tonic::Request<pb::SendInputRequest>,
    ) -> Result<tonic::Response<pb::SendInputResponse>, Status> {
        let req = req.into_inner();
        let failure = self.0.input_failures.lock().unwrap().pop_front();
        if let Some(code) = failure {
            return Err(Status::new(code, "input refused by the test"));
        }
        let pid = self.find(&req.process)?;
        let mut procs = self.0.procs.lock().unwrap();
        let p = procs.get_mut(&pid).unwrap();
        let mut duplicate = false;
        if req.sequence > 0 {
            let last = p.applied_seq.get(&req.writer_id).copied();
            match last {
                Some(l) if req.sequence <= l => duplicate = true,
                Some(l) if req.sequence != l + 1 => {
                    return Err(fs_err(
                        pb::ErrorReason::SequenceGap,
                        tonic::Code::FailedPrecondition,
                        "gap",
                        &[("expected_sequence", (l + 1).to_string())],
                    ));
                }
                _ => {}
            }
            if !duplicate {
                p.applied_seq.insert(req.writer_id.clone(), req.sequence);
            }
        }
        if !duplicate {
            let data = match req.input.and_then(|i| i.input) {
                Some(pb::process_input::Input::Stdin(d))
                | Some(pb::process_input::Input::Pty(d)) => d,
                None => vec![],
            };
            match &p.stdin {
                Some(tx) => {
                    let _ = tx.send(Some(data));
                }
                None => return Err(Status::failed_precondition("stdin closed")),
            }
        }
        let lost = &self.0.lose_input_replies;
        if lost
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(Status::unavailable("reply lost by the test"));
        }
        Ok(tonic::Response::new(pb::SendInputResponse {
            applied_sequence: p.applied_seq.get(&req.writer_id).copied().unwrap_or(0),
            duplicate,
        }))
    }

    async fn stream_input(
        &self,
        req: tonic::Request<tonic::Streaming<pb::StreamInputRequest>>,
    ) -> Result<tonic::Response<pb::StreamInputResponse>, Status> {
        let mut s = req.into_inner();
        let mut pid = None;
        let mut total = 0u64;
        while let Some(msg) = s.message().await? {
            match msg.message {
                Some(pb::stream_input_request::Message::Process(sel)) => {
                    pid = Some(self.find(&Some(sel))?)
                }
                Some(pb::stream_input_request::Message::Input(i)) => {
                    let pid = pid.ok_or_else(|| Status::invalid_argument("process first"))?;
                    if let Some(
                        pb::process_input::Input::Stdin(d) | pb::process_input::Input::Pty(d),
                    ) = i.input
                    {
                        total += d.len() as u64;
                        if let Some(tx) = &self.0.procs.lock().unwrap()[&pid].stdin {
                            let _ = tx.send(Some(d));
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(tonic::Response::new(pb::StreamInputResponse {
            bytes_written: total,
        }))
    }

    async fn signal_process(
        &self,
        req: tonic::Request<pb::SignalProcessRequest>,
    ) -> Result<tonic::Response<pb::SignalProcessResponse>, Status> {
        let req = req.into_inner();
        let pid = self.find(&req.process)?;
        self.0
            .signalled
            .lock()
            .unwrap()
            .push((pid, req.signal, req.process_group));
        self.finish_with(pid, None, false, String::new(), req.signal);
        Ok(tonic::Response::new(pb::SignalProcessResponse {}))
    }

    async fn close_stdin(
        &self,
        req: tonic::Request<pb::CloseStdinRequest>,
    ) -> Result<tonic::Response<pb::CloseStdinResponse>, Status> {
        let pid = self.find(&req.into_inner().process)?;
        if let Some(tx) = self
            .0
            .procs
            .lock()
            .unwrap()
            .get_mut(&pid)
            .unwrap()
            .stdin
            .take()
        {
            let _ = tx.send(None);
        }
        Ok(tonic::Response::new(pb::CloseStdinResponse {}))
    }

    async fn resize_pty(
        &self,
        _: tonic::Request<pb::ResizePtyRequest>,
    ) -> Result<tonic::Response<pb::ResizePtyResponse>, Status> {
        Ok(tonic::Response::new(pb::ResizePtyResponse {}))
    }

    async fn get_exec_record(
        &self,
        _: tonic::Request<pb::GetExecRecordRequest>,
    ) -> Result<tonic::Response<pb::GetExecRecordResponse>, Status> {
        Ok(tonic::Response::new(pb::GetExecRecordResponse::default()))
    }

    async fn advance_epoch(
        &self,
        req: tonic::Request<pb::AdvanceEpochRequest>,
    ) -> Result<tonic::Response<pb::AdvanceEpochResponse>, Status> {
        Ok(tonic::Response::new(pb::AdvanceEpochResponse {
            epoch: req.into_inner().epoch,
            killed: 0,
        }))
    }

    async fn put_service(
        &self,
        _: tonic::Request<pb::PutServiceRequest>,
    ) -> Result<tonic::Response<pb::PutServiceResponse>, Status> {
        Err(Status::unimplemented("mock: services"))
    }

    async fn delete_service(
        &self,
        _: tonic::Request<pb::DeleteServiceRequest>,
    ) -> Result<tonic::Response<pb::DeleteServiceResponse>, Status> {
        Err(Status::unimplemented("mock: services"))
    }

    async fn list_services(
        &self,
        _: tonic::Request<pb::ListServicesRequest>,
    ) -> Result<tonic::Response<pb::ListServicesResponse>, Status> {
        Err(Status::unimplemented("mock: services"))
    }

    async fn control_service(
        &self,
        _: tonic::Request<pb::ControlServiceRequest>,
    ) -> Result<tonic::Response<pb::ControlServiceResponse>, Status> {
        Err(Status::unimplemented("mock: services"))
    }

    async fn get_service_logs(
        &self,
        _: tonic::Request<pb::GetServiceLogsRequest>,
    ) -> Result<tonic::Response<pb::GetServiceLogsResponse>, Status> {
        Err(Status::unimplemented("mock: services"))
    }
}

// --------------------------------------------------------------- filesystem

#[tonic::async_trait]
impl AgentRunsService for Svc {
    async fn list_agent_runs(
        &self,
        req: tonic::Request<pb::ListAgentRunsRequest>,
    ) -> Result<tonic::Response<pb::ListAgentRunsResponse>, Status> {
        let after = req.into_inner().after_run_id;
        if let Some(page) = *self.0.agent_runs_page.lock().unwrap() {
            return Ok(tonic::Response::new(page(&after)));
        }
        let runs = self.0.agent_runs.lock().unwrap();
        let Some(runs) = runs.as_ref() else {
            return Err(Status::unimplemented(""));
        };
        let mut rest = runs.iter().filter(|r| r.run_id > after);
        let runs: Vec<_> = rest.next().cloned().into_iter().collect();
        let next_run_id = match rest.next() {
            Some(_) => runs[0].run_id.clone(),
            None => String::new(),
        };
        Ok(tonic::Response::new(pb::ListAgentRunsResponse {
            runs,
            next_run_id,
        }))
    }
}

#[tonic::async_trait]
impl FilesystemService for Svc {
    type WatchDirStream = Stream<pb::WatchDirResponse>;
    type ReadFileStream = Stream<pb::ReadFileResponse>;

    async fn stat(
        &self,
        req: tonic::Request<pb::StatRequest>,
    ) -> Result<tonic::Response<pb::StatResponse>, Status> {
        let req = req.into_inner();
        self.run_as("Stat", &req.path, &req.run_as)?;
        let namespace = mock_namespace(&req.xattr_namespace)?;
        let path = req.path;
        if self.0.is_dir(&path) {
            return Ok(tonic::Response::new(pb::StatResponse {
                entry: Some(dir_entry(&path)),
            }));
        }
        let files = self.0.files.lock().unwrap();
        let data = files.get(&path).ok_or_else(|| {
            fs_err(
                pb::ErrorReason::PathNotFound,
                tonic::Code::NotFound,
                "missing",
                &[("path", path.clone())],
            )
        })?;
        let size = data.len() as u64;
        drop(files);
        Ok(tonic::Response::new(pb::StatResponse {
            entry: Some(self.0.entry_for(&path, size, &namespace)),
        }))
    }

    async fn list_dir(
        &self,
        req: tonic::Request<pb::ListDirRequest>,
    ) -> Result<tonic::Response<pb::ListDirResponse>, Status> {
        let req = req.into_inner();
        self.run_as("ListDir", &req.path, &req.run_as)?;
        let namespace = mock_namespace(&req.xattr_namespace)?;
        let dir = req.path.trim_end_matches('/').to_string() + "/";
        // Entries at most `depth` levels below `dir` (0: no limit, the
        // mock's original behaviour): files, and directories (made or
        // implied by a file's path).
        let within = |p: &str| {
            p.strip_prefix(&dir).is_some_and(|rest| {
                !rest.is_empty()
                    && (req.depth == 0 || rest.split('/').count() <= req.depth as usize)
            })
        };
        let files = self.0.files.lock().unwrap();
        let mut dirs: std::collections::BTreeSet<String> = self.0.dirs.lock().unwrap().clone();
        for p in files.keys() {
            let mut cur = p.as_str();
            while let Some((parent, _)) = cur.rsplit_once('/') {
                if parent.is_empty() {
                    break;
                }
                dirs.insert(parent.to_string());
                cur = parent;
            }
        }
        let mut entries: Vec<_> = files
            .iter()
            .filter(|(p, _)| within(p))
            .map(|(p, d)| self.0.entry_for(p, d.len() as u64, &namespace))
            .chain(
                dirs.iter()
                    .filter(|p| req.depth != 0 && within(p))
                    .map(|p| dir_entry(p)),
            )
            .collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(tonic::Response::new(pb::ListDirResponse {
            entries,
            next_page_token: String::new(),
        }))
    }

    async fn make_dir(
        &self,
        req: tonic::Request<pb::MakeDirRequest>,
    ) -> Result<tonic::Response<pb::MakeDirResponse>, Status> {
        let req = req.into_inner();
        self.run_as("MakeDir", &req.path, &req.run_as)?;
        let path = req.path.trim_end_matches('/').to_string();
        let created = !self.0.is_dir(&path);
        {
            let mut dirs = self.0.dirs.lock().unwrap();
            if req.parents {
                // `mkdir -p`: every missing ancestor exists afterwards.
                let mut cur = path.as_str();
                while let Some((parent, _)) = cur.rsplit_once('/') {
                    if parent.is_empty() {
                        break;
                    }
                    dirs.insert(parent.to_string());
                    cur = parent;
                }
            }
            dirs.insert(path.clone());
        }
        Ok(tonic::Response::new(pb::MakeDirResponse {
            // A directory made as a user belongs to that user.
            entry: Some(pb::EntryInfo {
                owner: if req.run_as.is_empty() {
                    self.0.agent_user()
                } else {
                    req.run_as.clone()
                },
                ..dir_entry(&path)
            }),
            created,
        }))
    }

    async fn r#move(
        &self,
        req: tonic::Request<pb::MoveRequest>,
    ) -> Result<tonic::Response<pb::MoveResponse>, Status> {
        let req = req.into_inner();
        self.run_as("Move", &req.source, &req.run_as)?;
        let mut files = self.0.files.lock().unwrap();
        let data = files.remove(&req.source).ok_or_else(|| {
            fs_err(
                pb::ErrorReason::PathNotFound,
                tonic::Code::NotFound,
                "missing",
                &[],
            )
        })?;
        let size = data.len() as u64;
        files.insert(req.destination.clone(), data);
        drop(files);
        let mut attrs = self.0.file_attrs.lock().unwrap();
        if let Some(a) = attrs.remove(&req.source) {
            attrs.insert(req.destination.clone(), a);
        }
        drop(attrs);
        Ok(tonic::Response::new(pb::MoveResponse {
            entry: Some(self.0.entry_for(&req.destination, size, "user.cua.meta.")),
        }))
    }

    async fn remove(
        &self,
        req: tonic::Request<pb::RemoveRequest>,
    ) -> Result<tonic::Response<pb::RemoveResponse>, Status> {
        let req = req.into_inner();
        self.run_as("Remove", &req.path, &req.run_as)?;
        let path = req.path.trim_end_matches('/').to_string();
        self.0.file_attrs.lock().unwrap().remove(&path);
        let removed = self.0.files.lock().unwrap().remove(&path);
        // A directory: one made with `make_dir`, or implied by a file.
        let prefix = format!("{path}/");
        let is_dir = self.0.is_dir(&path);
        if removed.is_none() && is_dir {
            let mut files = self.0.files.lock().unwrap();
            let mut dirs = self.0.dirs.lock().unwrap();
            let busy = files.keys().any(|p| p.starts_with(&prefix))
                || dirs.iter().any(|p| p.starts_with(&prefix));
            if busy && !req.recursive {
                return Err(fs_err(
                    pb::ErrorReason::Unspecified,
                    tonic::Code::FailedPrecondition,
                    "directory not empty",
                    &[],
                ));
            }
            files.retain(|p, _| !p.starts_with(&prefix));
            dirs.retain(|p| p != &path && !p.starts_with(&prefix));
            return Ok(tonic::Response::new(pb::RemoveResponse {}));
        }
        if removed.is_none() && !req.missing_ok {
            return Err(fs_err(
                pb::ErrorReason::PathNotFound,
                tonic::Code::NotFound,
                "missing",
                &[],
            ));
        }
        Ok(tonic::Response::new(pb::RemoveResponse {}))
    }

    async fn watch_dir(
        &self,
        _: tonic::Request<pb::WatchDirRequest>,
    ) -> Result<tonic::Response<Self::WatchDirStream>, Status> {
        Err(Status::unimplemented("mock"))
    }

    async fn create_watcher(
        &self,
        _: tonic::Request<pb::CreateWatcherRequest>,
    ) -> Result<tonic::Response<pb::CreateWatcherResponse>, Status> {
        Err(Status::unimplemented("mock"))
    }

    async fn get_watcher_events(
        &self,
        _: tonic::Request<pb::GetWatcherEventsRequest>,
    ) -> Result<tonic::Response<pb::GetWatcherEventsResponse>, Status> {
        Err(Status::unimplemented("mock"))
    }

    async fn remove_watcher(
        &self,
        _: tonic::Request<pb::RemoveWatcherRequest>,
    ) -> Result<tonic::Response<pb::RemoveWatcherResponse>, Status> {
        Err(Status::unimplemented("mock"))
    }

    async fn read_file(
        &self,
        req: tonic::Request<pb::ReadFileRequest>,
    ) -> Result<tonic::Response<Self::ReadFileStream>, Status> {
        let req = req.into_inner();
        self.run_as("ReadFile", &req.path, &req.run_as)?;
        let namespace = mock_namespace(&req.xattr_namespace)?;
        let data = self.0.file(&req.path).ok_or_else(|| {
            fs_err(
                pb::ErrorReason::PathNotFound,
                tonic::Code::NotFound,
                "missing",
                &[("path", req.path.clone())],
            )
        })?;
        if req.bulk_slot != 0 {
            let (n, sha) = self
                .0
                .bulk_stage(req.bulk_slot, req.offset, req.length, &data)?;
            self.0.observed.bulk_reads.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::channel(2);
            let _ = tx
                .send(Ok(pb::ReadFileResponse {
                    message: Some(pb::read_file_response::Message::Entry(entry(
                        &req.path,
                        data.len() as u64,
                    ))),
                }))
                .await;
            let _ = tx
                .send(Ok(pb::ReadFileResponse {
                    message: Some(pb::read_file_response::Message::End(pb::ReadFileEnd {
                        bytes_read: n,
                        sha256: sha,
                    })),
                }))
                .await;
            return Ok(tonic::Response::new(Box::pin(ReceiverStream::new(rx))));
        }
        let chunk = if req.chunk_size == 0 {
            1 << 20
        } else {
            req.chunk_size as usize
        };
        let kernel_file = self.0.kernel_files.lock().unwrap().get(&req.path).copied();
        // Like the real server, whose seek fails past the largest file of its
        // filesystem (16 TiB on ext4).
        if req.offset > 1 << 44 {
            return Err(Status::invalid_argument("Invalid argument (os error 22)"));
        }
        if req.offset > 0 && kernel_file == Some(true) {
            return Err(fs_err(
                pb::ErrorReason::Internal,
                tonic::Code::Internal,
                "Illegal seek (os error 29)",
                &[("path", req.path.clone())],
            ));
        }
        let start = match kernel_file {
            Some(_) if req.offset > 0 => data.len(),
            _ => (req.offset as usize).min(data.len()),
        };
        let end = if req.length == 0 {
            data.len()
        } else {
            start.saturating_add(req.length as usize).min(data.len())
        };
        let path = req.path.clone();
        let first = self.0.entry_for(&path, data.len() as u64, &namespace);
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            let mut hasher = Sha256::new();
            let _ = tx
                .send(Ok(pb::ReadFileResponse {
                    message: Some(pb::read_file_response::Message::Entry(first)),
                }))
                .await;
            let mut off = start;
            while off < end {
                let e = (off + chunk).min(end);
                hasher.update(&data[off..e]);
                let msg = pb::ReadFileResponse {
                    message: Some(pb::read_file_response::Message::Chunk(pb::FileChunk {
                        offset: off as u64,
                        data: data[off..e].to_vec(),
                    })),
                };
                if tx.send(Ok(msg)).await.is_err() {
                    return;
                }
                off = e;
            }
            let _ = tx
                .send(Ok(pb::ReadFileResponse {
                    message: Some(pb::read_file_response::Message::End(pb::ReadFileEnd {
                        bytes_read: (end - start) as u64,
                        sha256: if req.compute_sha256 {
                            hex::encode(hasher.finalize())
                        } else {
                            String::new()
                        },
                    })),
                }))
                .await;
        });
        Ok(tonic::Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn write_file(
        &self,
        req: tonic::Request<tonic::Streaming<pb::WriteFileRequest>>,
    ) -> Result<tonic::Response<pb::WriteFileResponse>, Status> {
        self.0
            .observed
            .write_file_streams
            .fetch_add(1, Ordering::Relaxed);
        let mut s = req.into_inner();
        let header = match s.message().await?.and_then(|m| m.message) {
            Some(pb::write_file_request::Message::Header(h)) => h,
            _ => return Err(Status::invalid_argument("header first")),
        };
        let mut data = Vec::with_capacity(header.expected_size as usize);
        while let Some(m) = s.next().await {
            if let Some(pb::write_file_request::Message::Data(d)) = m?.message {
                data.extend_from_slice(&d);
            }
        }
        let sha = hex::encode(Sha256::digest(&data));
        if !header.expected_sha256.is_empty() && header.expected_sha256 != sha {
            return Err(fs_err(
                pb::ErrorReason::ChecksumMismatch,
                tonic::Code::DataLoss,
                "sha",
                &[],
            ));
        }
        let size = data.len() as u64;
        self.0.write_as(&header, data)?;
        Ok(tonic::Response::new(pb::WriteFileResponse {
            entry: Some(self.0.entry_for(
                &header.path,
                size,
                &mock_namespace(&header.xattr_namespace)?,
            )),
            sha256: sha,
        }))
    }

    async fn begin_upload(
        &self,
        req: tonic::Request<pb::BeginUploadRequest>,
    ) -> Result<tonic::Response<pb::BeginUploadResponse>, Status> {
        let req = req.into_inner();
        let header = req.header.unwrap_or_default();
        check_run_as(&header.run_as)?;
        let id = if req.upload_id.is_empty() {
            format!("srv-{}", rand::random::<u64>())
        } else {
            req.upload_id
        };
        let mut uploads = self.0.uploads.lock().unwrap();
        let up = uploads.entry(id.clone()).or_insert_with(|| Upload {
            path: header.path.clone(),
            header: header.clone(),
            data: vec![],
        });
        if up.path != header.path {
            *up = Upload {
                path: header.path.clone(),
                header,
                data: vec![],
            };
        }
        Ok(tonic::Response::new(pb::BeginUploadResponse {
            upload_id: id,
            received_bytes: up.data.len() as u64,
            max_chunk_bytes: 4 << 20,
            expires_at: None,
        }))
    }

    async fn upload_chunk(
        &self,
        req: tonic::Request<pb::UploadChunkRequest>,
    ) -> Result<tonic::Response<pb::UploadChunkResponse>, Status> {
        self.0
            .observed
            .upload_chunks
            .fetch_add(1, Ordering::Relaxed);
        let mut req = req.into_inner();
        if req.bulk_slot != 0 {
            req.data = self.0.bulk_fetch(req.bulk_slot, req.bulk_len)?;
            self.0.observed.bulk_chunks.fetch_add(1, Ordering::Relaxed);
        }
        let mut uploads = self.0.uploads.lock().unwrap();
        let up = uploads.get_mut(&req.upload_id).ok_or_else(|| {
            fs_err(
                pb::ErrorReason::SessionNotFound,
                tonic::Code::NotFound,
                "no upload",
                &[],
            )
        })?;
        let received = up.data.len() as u64;
        let end = req.offset + req.data.len() as u64;
        let mut duplicate = false;
        if end <= received {
            duplicate = true;
        } else if req.offset != received {
            return Err(fs_err(
                pb::ErrorReason::OffsetMismatch,
                tonic::Code::FailedPrecondition,
                "offset",
                &[("expected_offset", received.to_string())],
            ));
        } else {
            up.data.extend_from_slice(&req.data);
        }
        Ok(tonic::Response::new(pb::UploadChunkResponse {
            received_bytes: up.data.len() as u64,
            duplicate,
            expires_at: None,
        }))
    }

    async fn commit_upload(
        &self,
        req: tonic::Request<pb::CommitUploadRequest>,
    ) -> Result<tonic::Response<pb::CommitUploadResponse>, Status> {
        let req = req.into_inner();
        let up = self
            .0
            .uploads
            .lock()
            .unwrap()
            .remove(&req.upload_id)
            .ok_or_else(|| {
                fs_err(
                    pb::ErrorReason::SessionNotFound,
                    tonic::Code::NotFound,
                    "no upload",
                    &[],
                )
            })?;
        let sha = hex::encode(Sha256::digest(&up.data));
        let expected = if req.sha256.is_empty() {
            up.header.expected_sha256.clone()
        } else {
            req.sha256
        };
        if !expected.is_empty() && expected != sha {
            return Err(fs_err(
                pb::ErrorReason::ChecksumMismatch,
                tonic::Code::DataLoss,
                "sha",
                &[],
            ));
        }
        let size = up.data.len() as u64;
        self.0.write_as(&up.header, up.data)?;
        Ok(tonic::Response::new(pb::CommitUploadResponse {
            entry: Some(self.0.entry_for(
                &up.path,
                size,
                &mock_namespace(&up.header.xattr_namespace)?,
            )),
            sha256: sha,
        }))
    }

    async fn abort_upload(
        &self,
        req: tonic::Request<pb::AbortUploadRequest>,
    ) -> Result<tonic::Response<pb::AbortUploadResponse>, Status> {
        self.0
            .uploads
            .lock()
            .unwrap()
            .remove(&req.into_inner().upload_id);
        Ok(tonic::Response::new(pb::AbortUploadResponse {}))
    }

    async fn create_signed_url(
        &self,
        _: tonic::Request<pb::CreateSignedUrlRequest>,
    ) -> Result<tonic::Response<pb::CreateSignedUrlResponse>, Status> {
        Err(Status::unimplemented("mock"))
    }
}

// ----------------------------------------------------------------- computer

/// The 1x1 PNG the mock returns as a screenshot.
pub const MOCK_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

#[tonic::async_trait]
impl ComputerService for Svc {
    async fn screenshot(
        &self,
        req: tonic::Request<pb::ScreenshotRequest>,
    ) -> Result<tonic::Response<pb::ScreenshotResponse>, Status> {
        let req = req.into_inner();
        self.0
            .observed
            .screenshots
            .lock()
            .unwrap()
            .push(req.clone());
        // The mock "screen" is 1280x800 logical points at scale 1; the PNG is
        // a 1x1 placeholder, but geometry is reported as a real driver would.
        let mut bounds = match &req.source {
            Some(pb::screenshot_request::Source::Window(w)) => self
                .0
                .windows
                .lock()
                .unwrap()
                .iter()
                .find(|i| i.r#ref.as_ref().map(|r| &r.id) == Some(&w.id))
                .and_then(|i| i.bounds)
                .ok_or_else(|| Status::not_found(format!("no window {}", w.id)))?,
            _ => pb::Rect {
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 800.0,
            },
        };
        if let Some(r) = req.region {
            bounds = pb::Rect {
                x: bounds.x + r.x,
                y: bounds.y + r.y,
                width: r.width,
                height: r.height,
            };
        }
        let long = bounds.width.max(bounds.height);
        let scale = if req.max_dimension > 0 && long > req.max_dimension as f64 {
            req.max_dimension as f64 / long
        } else {
            1.0
        };
        Ok(tonic::Response::new(pb::ScreenshotResponse {
            logical_bounds: Some(bounds),
            image: MOCK_PNG.to_vec(),
            format: pb::ImageFormat::Png as i32,
            image_size: Some(pb::PixelSize {
                width: (bounds.width * scale).round() as u32,
                height: (bounds.height * scale).round() as u32,
            }),
            native_size: Some(pb::PixelSize {
                width: bounds.width as u32,
                height: bounds.height as u32,
            }),
            scale,
            screenshot_id: "shot-1".into(),
            display_id: "primary".into(),
            ..Default::default()
        }))
    }

    async fn pointer(
        &self,
        req: tonic::Request<pb::PointerRequest>,
    ) -> Result<tonic::Response<pb::PointerResponse>, Status> {
        let req = req.into_inner();
        let pos = match &req.action {
            Some(pb::pointer_request::Action::Click(c)) => c.position,
            Some(pb::pointer_request::Action::Move(m)) => m.position,
            Some(pb::pointer_request::Action::Drag(d)) => d.to,
            _ => None,
        };
        if let Some(p) = pos {
            *self.0.cursor.lock().unwrap() = (p.x, p.y);
        }
        self.0
            .observed
            .pointer
            .lock()
            .unwrap()
            .push(format!("{:?}", req.action));
        let (x, y) = *self.0.cursor.lock().unwrap();
        Ok(tonic::Response::new(pb::PointerResponse {
            report: Some(pb::DeliveryReport {
                delivery: pb::Delivery::Foreground as i32,
                pointer_moved: !self.0.pointer_not_moved.load(Ordering::Relaxed),
                ..Default::default()
            }),
            cursor_position: Some(pb::Point { x, y }),
        }))
    }

    async fn keyboard(
        &self,
        req: tonic::Request<pb::KeyboardRequest>,
    ) -> Result<tonic::Response<pb::KeyboardResponse>, Status> {
        self.0
            .observed
            .keyboard
            .lock()
            .unwrap()
            .push(format!("{:?}", req.into_inner().action));
        Ok(tonic::Response::new(pb::KeyboardResponse { report: None }))
    }

    async fn get_clipboard(
        &self,
        _: tonic::Request<pb::GetClipboardRequest>,
    ) -> Result<tonic::Response<pb::GetClipboardResponse>, Status> {
        let (text, generation) = self.0.clipboard.lock().unwrap().clone();
        Ok(tonic::Response::new(pb::GetClipboardResponse {
            content: Some(pb::ClipboardContent {
                text,
                file_paths: vec![],
                image_png: None,
            }),
            generation,
        }))
    }

    async fn set_clipboard(
        &self,
        req: tonic::Request<pb::SetClipboardRequest>,
    ) -> Result<tonic::Response<pb::SetClipboardResponse>, Status> {
        let mut cb = self.0.clipboard.lock().unwrap();
        cb.0 = req.into_inner().content.and_then(|c| c.text);
        cb.1 += 1;
        Ok(tonic::Response::new(pb::SetClipboardResponse {
            generation: cb.1,
        }))
    }

    async fn get_cursor_position(
        &self,
        _: tonic::Request<pb::GetCursorPositionRequest>,
    ) -> Result<tonic::Response<pb::GetCursorPositionResponse>, Status> {
        let (x, y) = *self.0.cursor.lock().unwrap();
        Ok(tonic::Response::new(pb::GetCursorPositionResponse {
            position: Some(pb::Point { x, y }),
            display_id: "primary".into(),
        }))
    }

    async fn list_displays(
        &self,
        _: tonic::Request<pb::ListDisplaysRequest>,
    ) -> Result<tonic::Response<pb::ListDisplaysResponse>, Status> {
        Ok(tonic::Response::new(pb::ListDisplaysResponse {
            displays: vec![pb::Display {
                id: "primary".into(),
                name: "MOCK-0".into(),
                primary: true,
                scale_factor: 1.0,
                native_size: Some(pb::PixelSize {
                    width: 1280,
                    height: 800,
                }),
                bounds: Some(pb::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 1280.0,
                    height: 800.0,
                }),
                ..Default::default()
            }],
        }))
    }
}

impl Svc {
    fn window_mut<T>(
        &self,
        r: &Option<pb::WindowRef>,
        f: impl FnOnce(&mut pb::WindowInfo) -> T,
    ) -> Result<T, Status> {
        let id = r.as_ref().map(|r| r.id.clone()).unwrap_or_default();
        let mut ws = self.0.windows.lock().unwrap();
        let w = ws
            .iter_mut()
            .find(|w| w.r#ref.as_ref().map(|r| r.id.as_str()) == Some(id.as_str()))
            .ok_or_else(|| {
                status_with_reason(
                    tonic::Code::NotFound,
                    pb::ErrorReason::TargetUnavailable,
                    format!("no window {id}"),
                    std::iter::empty(),
                )
            })?;
        Ok(f(w))
    }

    fn log_window(&self, line: String) {
        self.0.observed.windows.lock().unwrap().push(line);
    }
}

#[tonic::async_trait]
impl WindowsService for Svc {
    async fn list_windows(
        &self,
        req: tonic::Request<pb::ListWindowsRequest>,
    ) -> Result<tonic::Response<pb::ListWindowsResponse>, Status> {
        let f = req.into_inner().filter.unwrap_or_default();
        let lower = |s: &str| s.to_lowercase();
        let windows = self
            .0
            .windows
            .lock()
            .unwrap()
            .iter()
            .filter(|w| {
                let app = w.app.as_ref().map(|a| a.name.as_str()).unwrap_or_default();
                (f.title_contains.is_empty() || lower(&w.title).contains(&lower(&f.title_contains)))
                    && (f.app_name_contains.is_empty()
                        || lower(app).contains(&lower(&f.app_name_contains)))
                    && (f.pid == 0 || w.app.as_ref().map(|a| a.pid) == Some(f.pid))
            })
            .cloned()
            .collect();
        Ok(tonic::Response::new(pb::ListWindowsResponse { windows }))
    }

    type WatchWindowsStream = Stream<pb::WatchWindowsResponse>;

    async fn watch_windows(
        &self,
        _: tonic::Request<pb::WatchWindowsRequest>,
    ) -> Result<tonic::Response<Self::WatchWindowsStream>, Status> {
        Err(Status::unimplemented("mock: WatchWindows"))
    }

    async fn get_window(
        &self,
        req: tonic::Request<pb::GetWindowRequest>,
    ) -> Result<tonic::Response<pb::GetWindowResponse>, Status> {
        let w = self.window_mut(&req.into_inner().window, |w| w.clone())?;
        Ok(tonic::Response::new(pb::GetWindowResponse {
            window: Some(w),
        }))
    }

    async fn activate_window(
        &self,
        req: tonic::Request<pb::ActivateWindowRequest>,
    ) -> Result<tonic::Response<pb::ActivateWindowResponse>, Status> {
        let r = req.into_inner().window;
        let id = r.as_ref().map(|r| r.id.clone()).unwrap_or_default();
        self.window_mut(&r, |_| ())?;
        for w in self.0.windows.lock().unwrap().iter_mut() {
            w.focused = w.r#ref.as_ref().map(|r| &r.id) == Some(&id);
        }
        self.log_window(format!("activate {id}"));
        let w = self.window_mut(&r, |w| w.clone())?;
        Ok(tonic::Response::new(pb::ActivateWindowResponse {
            window: Some(w),
        }))
    }

    async fn set_window_bounds(
        &self,
        req: tonic::Request<pb::SetWindowBoundsRequest>,
    ) -> Result<tonic::Response<pb::SetWindowBoundsResponse>, Status> {
        let req = req.into_inner();
        let w = self.window_mut(&req.window, |w| {
            let b = w.bounds.get_or_insert_with(Default::default);
            if let Some(p) = req.position {
                b.x = p.x;
                b.y = p.y;
            }
            if let Some(v) = req.width {
                b.width = v;
            }
            if let Some(v) = req.height {
                b.height = v;
            }
            w.clone()
        })?;
        let b = w.bounds.unwrap_or_default();
        self.log_window(format!(
            "bounds {} {},{},{},{}",
            w.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or_default(),
            b.x,
            b.y,
            b.width,
            b.height
        ));
        Ok(tonic::Response::new(pb::SetWindowBoundsResponse {
            window: Some(w),
        }))
    }

    async fn minimize_window(
        &self,
        req: tonic::Request<pb::MinimizeWindowRequest>,
    ) -> Result<tonic::Response<pb::MinimizeWindowResponse>, Status> {
        let w = self.window_mut(&req.into_inner().window, |w| {
            w.state = pb::WindowState::Minimized as i32;
            w.clone()
        })?;
        self.log_window(format!(
            "minimize {}",
            w.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or_default()
        ));
        Ok(tonic::Response::new(pb::MinimizeWindowResponse {
            window: Some(w),
        }))
    }

    async fn maximize_window(
        &self,
        req: tonic::Request<pb::MaximizeWindowRequest>,
    ) -> Result<tonic::Response<pb::MaximizeWindowResponse>, Status> {
        let w = self.window_mut(&req.into_inner().window, |w| {
            w.state = pb::WindowState::Maximized as i32;
            w.clone()
        })?;
        self.log_window(format!(
            "maximize {}",
            w.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or_default()
        ));
        Ok(tonic::Response::new(pb::MaximizeWindowResponse {
            window: Some(w),
        }))
    }

    async fn restore_window(
        &self,
        req: tonic::Request<pb::RestoreWindowRequest>,
    ) -> Result<tonic::Response<pb::RestoreWindowResponse>, Status> {
        let w = self.window_mut(&req.into_inner().window, |w| {
            w.state = pb::WindowState::Normal as i32;
            w.clone()
        })?;
        Ok(tonic::Response::new(pb::RestoreWindowResponse {
            window: Some(w),
        }))
    }

    async fn close_window(
        &self,
        req: tonic::Request<pb::CloseWindowRequest>,
    ) -> Result<tonic::Response<pb::CloseWindowResponse>, Status> {
        let r = req.into_inner().window;
        self.window_mut(&r, |_| ())?;
        let id = r.map(|r| r.id).unwrap_or_default();
        self.0
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.r#ref.as_ref().map(|r| &r.id) != Some(&id));
        self.log_window(format!("close {id}"));
        Ok(tonic::Response::new(pb::CloseWindowResponse {
            closed: true,
        }))
    }

    async fn launch_app(
        &self,
        req: tonic::Request<pb::LaunchAppRequest>,
    ) -> Result<tonic::Response<pb::LaunchAppResponse>, Status> {
        let req = req.into_inner();
        let app = match req.app.and_then(|a| a.app) {
            Some(pb::app_spec::App::AppId(s))
            | Some(pb::app_spec::App::Executable(s))
            | Some(pb::app_spec::App::Name(s)) => s,
            None => return Err(Status::invalid_argument("app is required")),
        };
        self.log_window(format!("launch {app} {}", req.args.join(" ")));
        let pid = self.0.next_pid.fetch_add(1, Ordering::Relaxed);
        Ok(tonic::Response::new(pb::LaunchAppResponse {
            pid,
            windows: vec![],
        }))
    }

    async fn open(
        &self,
        req: tonic::Request<pb::OpenRequest>,
    ) -> Result<tonic::Response<pb::OpenResponse>, Status> {
        let target = match req.into_inner().target {
            Some(pb::open_request::Target::Url(u)) => u,
            Some(pb::open_request::Target::Path(p)) => p,
            None => return Err(Status::invalid_argument("target is required")),
        };
        self.log_window(format!("open {target}"));
        Ok(tonic::Response::new(pb::OpenResponse { pid: 0 }))
    }
}

fn mock_nodes() -> Vec<pb::AccessibilityNode> {
    let node = |id: &str, parent: &str, depth: u32, role: &str, name: &str, x: f64, y: f64| {
        pb::AccessibilityNode {
            element_id: id.into(),
            parent_id: parent.into(),
            depth,
            role: role.into(),
            name: name.into(),
            bounds: Some(pb::Rect {
                x,
                y,
                width: 80.0,
                height: 24.0,
            }),
            actions: vec![pb::AccessibilityAction::Press as i32],
            ..Default::default()
        }
    };
    vec![
        node("e0", "", 0, "window", "Terminal", 100.0, 50.0),
        node("e1", "e0", 1, "button", "OK", 140.0, 90.0),
        node("e2", "e0", 1, "text_field", "Search", 240.0, 90.0),
    ]
}

#[tonic::async_trait]
impl AccessibilityService for Svc {
    async fn get_tree(
        &self,
        req: tonic::Request<pb::GetTreeRequest>,
    ) -> Result<tonic::Response<pb::GetTreeResponse>, Status> {
        let req = req.into_inner();
        let mut nodes = mock_nodes();
        if req.max_depth > 0 {
            nodes.retain(|n| n.depth <= req.max_depth);
        }
        Ok(tonic::Response::new(pb::GetTreeResponse {
            snapshot_id: "ax-1".into(),
            window: req.window,
            nodes,
            truncated: false,
        }))
    }

    async fn find(
        &self,
        req: tonic::Request<pb::FindRequest>,
    ) -> Result<tonic::Response<pb::FindResponse>, Status> {
        let q = req.into_inner().query.unwrap_or_default();
        let nodes = mock_nodes()
            .into_iter()
            .filter(|n| {
                (q.role.is_empty() || n.role == q.role)
                    && (q.name.is_empty() || n.name == q.name)
                    && (q.name_contains.is_empty()
                        || n.name
                            .to_lowercase()
                            .contains(&q.name_contains.to_lowercase()))
            })
            .collect();
        Ok(tonic::Response::new(pb::FindResponse {
            snapshot_id: "ax-1".into(),
            nodes,
        }))
    }

    async fn act(
        &self,
        req: tonic::Request<pb::ActRequest>,
    ) -> Result<tonic::Response<pb::ActResponse>, Status> {
        let req = req.into_inner();
        let el = req.element.unwrap_or_default();
        if !mock_nodes().iter().any(|n| n.element_id == el.element_id) {
            return Err(Status::not_found(format!("no element {}", el.element_id)));
        }
        let action = pb::AccessibilityAction::try_from(req.action)
            .map(|a| a.as_str_name().to_string())
            .unwrap_or_default();
        self.0
            .observed
            .accessibility
            .lock()
            .unwrap()
            .push(format!("act {} {action} {}", el.element_id, req.value));
        Ok(tonic::Response::new(pb::ActResponse { report: None }))
    }
}

#[tonic::async_trait]
impl StreamService for Svc {
    async fn list_targets(
        &self,
        req: tonic::Request<pb::ListTargetsRequest>,
    ) -> Result<tonic::Response<pb::ListTargetsResponse>, Status> {
        // The mock windows as window targets (when asked for), all streamable.
        let targets = if req.into_inner().include_windows {
            self.0
                .windows()
                .into_iter()
                .map(|w| pb::StreamTarget {
                    target: Some(pb::stream_target::Target::Window(w)),
                    available: true,
                    ..Default::default()
                })
                .collect()
        } else {
            vec![]
        };
        Ok(tonic::Response::new(pb::ListTargetsResponse {
            targets,
            ..Default::default()
        }))
    }

    async fn open_media(
        &self,
        req: tonic::Request<pb::OpenMediaRequest>,
    ) -> Result<tonic::Response<pb::OpenMediaResponse>, Status> {
        let req = req.into_inner();
        Ok(tonic::Response::new(pb::OpenMediaResponse {
            media_session_id: "media-1".into(),
            ticket: "ticket-abc".into(),
            ws_path: "/media?ticket=ticket-abc".into(),
            codec: pb::MediaCodec::H264 as i32,
            max_fps: if req.max_fps == 0 { 30 } else { req.max_fps },
            wire_version: cua_proto::MEDIA_WIRE_VERSION,
            ..Default::default()
        }))
    }

    async fn set_preferences(
        &self,
        _: tonic::Request<pb::SetPreferencesRequest>,
    ) -> Result<tonic::Response<pb::SetPreferencesResponse>, Status> {
        Ok(tonic::Response::new(pb::SetPreferencesResponse::default()))
    }

    async fn request_keyframe(
        &self,
        _: tonic::Request<pb::RequestKeyframeRequest>,
    ) -> Result<tonic::Response<pb::RequestKeyframeResponse>, Status> {
        Ok(tonic::Response::new(pb::RequestKeyframeResponse {}))
    }

    async fn close_media(
        &self,
        _: tonic::Request<pb::CloseMediaRequest>,
    ) -> Result<tonic::Response<pb::CloseMediaResponse>, Status> {
        Ok(tonic::Response::new(pb::CloseMediaResponse {}))
    }
}

impl MockState {
    /// Sends a presence event (for example `CursorShapeChanged`,
    /// `RosterHeartbeat` or a `ParticipantLeft` with a reason) to every
    /// joined participant, as the server would.
    pub fn presence_inject(&self, event: pb::join_response::Event) {
        self.presence_broadcast(event);
    }

    /// Sends `event` to every joined participant (bounded channels; a full or
    /// closed one is dropped).
    fn presence_broadcast(&self, event: pb::join_response::Event) {
        self.presence.lock().unwrap().retain(|(_, tx)| {
            tx.try_send(Ok(pb::JoinResponse {
                event: Some(event.clone()),
            }))
            .is_ok()
        });
    }
}

/// A minimal `PresenceService`: `Join` answers `joined` with a fresh
/// participant id, `UpdateCursor` broadcasts `cursor_moved`, `Leave`
/// broadcasts `participant_left`. The feature is only advertised after
/// `MockState::advertise(&["presence"])`.
#[tonic::async_trait]
impl PresenceService for Svc {
    type JoinStream = Stream<pb::JoinResponse>;

    async fn join(
        &self,
        req: tonic::Request<pb::JoinRequest>,
    ) -> Result<tonic::Response<Self::JoinStream>, Status> {
        let principal = req.into_inner().principal;
        let id = format!(
            "p-{}",
            self.0.next_participant.fetch_add(1, Ordering::SeqCst) + 1
        );
        let participant = pb::Participant {
            participant_id: id.clone(),
            principal,
            ..Default::default()
        };
        self.0
            .presence_broadcast(pb::join_response::Event::ParticipantJoined(
                participant.clone(),
            ));
        let (tx, rx) = mpsc::channel(64);
        let _ = tx.try_send(Ok(pb::JoinResponse {
            event: Some(pb::join_response::Event::Joined(pb::PresenceJoined {
                participant: Some(participant),
                roster: vec![],
                datagrams: self.0.presence_datagrams.lock().unwrap().clone(),
            })),
        }));
        self.0.presence.lock().unwrap().push((id, tx));
        Ok(tonic::Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn update_cursor(
        &self,
        req: tonic::Request<pb::UpdateCursorRequest>,
    ) -> Result<tonic::Response<pb::UpdateCursorResponse>, Status> {
        let r = req.into_inner();
        self.0
            .presence_broadcast(pb::join_response::Event::CursorMoved(pb::CursorMoved {
                participant_id: r.participant_id,
                cursor: r.cursor,
                at: Some({
                    let d = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default();
                    pbjson_types::Timestamp {
                        seconds: d.as_secs() as i64,
                        nanos: d.subsec_nanos() as i32,
                    }
                }),
            }));
        Ok(tonic::Response::new(pb::UpdateCursorResponse {}))
    }

    async fn leave(
        &self,
        req: tonic::Request<pb::LeaveRequest>,
    ) -> Result<tonic::Response<pb::LeaveResponse>, Status> {
        let id = req.into_inner().participant_id;
        self.0.presence.lock().unwrap().retain(|(p, _)| *p != id);
        self.0
            .presence_broadcast(pb::join_response::Event::ParticipantLeft(
                pb::ParticipantLeft {
                    participant_id: id,
                    reason: pb::LeaveReason::Left as i32,
                },
            ));
        Ok(tonic::Response::new(pb::LeaveResponse {}))
    }
}

#[tonic::async_trait]
impl TeleportService for Svc {
    async fn get_manifest(
        &self,
        req: tonic::Request<pb::GetManifestRequest>,
    ) -> Result<tonic::Response<pb::GetManifestResponse>, Status> {
        let app = req.into_inner().app;
        let unsupported = self.0.teleport_unsupported.lock().unwrap().contains(&app);
        Ok(tonic::Response::new(pb::GetManifestResponse {
            supported: !unsupported && !app.is_empty(),
            limitation: if unsupported {
                format!("mock: no provider for {app:?}")
            } else {
                String::new()
            },
            bundle_version: 1,
            ..Default::default()
        }))
    }

    async fn import_session(
        &self,
        req: tonic::Request<pb::ImportSessionRequest>,
    ) -> Result<tonic::Response<pb::ImportSessionResponse>, Status> {
        let req = req.into_inner();
        if let Some(refused) = &mut *self.0.teleport_interruptions.lock().unwrap()
            && refused.insert(req.offset)
        {
            return Err(Status::unavailable("interrupted by the test"));
        }
        let mut uploads = self.0.teleport_uploads.lock().unwrap();
        if req.offset == 0 {
            uploads
                .entry(req.import_id.clone())
                .or_insert_with(|| (req.app.clone(), Vec::new(), 0));
        }
        let Some((_, data, chunks)) = uploads.get_mut(&req.import_id) else {
            return Err(status_with_reason(
                tonic::Code::NotFound,
                pb::ErrorReason::SessionNotFound,
                "no import",
                std::iter::empty(),
            ));
        };
        let received = data.len() as u64;
        let end = req.offset + req.data.len() as u64;
        let duplicate = if req.offset == received {
            data.extend_from_slice(&req.data);
            *chunks += 1;
            false
        } else if end <= received {
            true
        } else {
            return Err(status_with_reason(
                tonic::Code::FailedPrecondition,
                pb::ErrorReason::OffsetMismatch,
                "offset",
                [("expected_offset".to_string(), received.to_string())],
            ));
        };
        let received = data.len() as u64;
        if !req.commit {
            return Ok(tonic::Response::new(pb::ImportSessionResponse {
                received_bytes: received,
                duplicate,
                result: None,
            }));
        }
        let digest = hex::encode(Sha256::digest(&data[..]));
        if !digest.eq_ignore_ascii_case(&req.sha256) {
            uploads.remove(&req.import_id);
            return Err(status_with_reason(
                tonic::Code::FailedPrecondition,
                pb::ErrorReason::ChecksumMismatch,
                format!("bundle sha256 {digest} does not match {}", req.sha256),
                std::iter::empty(),
            ));
        }
        let (app, bundle, chunks) = uploads.remove(&req.import_id).unwrap_or_default();
        let options = req.options.unwrap_or_default();
        self.0
            .teleport_imports
            .lock()
            .unwrap()
            .push(TeleportImport {
                import_id: req.import_id.clone(),
                app: app.clone(),
                bundle,
                chunks,
                options: options.clone(),
            });
        Ok(tonic::Response::new(pb::ImportSessionResponse {
            received_bytes: received,
            duplicate,
            result: Some(pb::ImportResult {
                imported: vec![app],
                skipped: vec![],
                launched: options.launch_after,
            }),
        }))
    }

    async fn wipe_import(
        &self,
        req: tonic::Request<pb::WipeImportRequest>,
    ) -> Result<tonic::Response<pb::WipeImportResponse>, Status> {
        let req = req.into_inner();
        self.0.teleport_wipes.lock().unwrap().push(req.clone());
        let mut imports = self.0.teleport_imports.lock().unwrap();
        let wiped: Vec<String> = if req.all {
            imports.drain(..).map(|i| i.import_id).collect()
        } else if imports.iter().any(|i| i.import_id == req.import_id) {
            imports.retain(|i| i.import_id != req.import_id);
            vec![req.import_id]
        } else {
            return Err(status_with_reason(
                tonic::Code::NotFound,
                pb::ErrorReason::SessionNotFound,
                format!("unknown or expired import {:?}", req.import_id),
                std::iter::empty(),
            ));
        };
        let mut wiped = wiped;
        wiped.dedup();
        Ok(tonic::Response::new(pb::WipeImportResponse {
            wiped_import_ids: wiped,
            removed_paths: vec![],
            keychain_items_removed: 0,
            cookie_rows_removed: 0,
        }))
    }

    async fn begin_receive_files(
        &self,
        req: tonic::Request<pb::BeginReceiveFilesRequest>,
    ) -> Result<tonic::Response<pb::BeginReceiveFilesResponse>, Status> {
        let req = req.into_inner();
        if req.conflict_policy() != pb::ConflictPolicy::Rename {
            return Err(Status::unimplemented("mock: transfers only keep both"));
        }
        self.0.transfers.lock().unwrap().insert(
            req.transfer_id.clone(),
            FileTransfer {
                subdir: req.destination_subdir,
                data: vec![vec![]; req.entries.len()],
                entries: req.entries.clone(),
            },
        );
        Ok(tonic::Response::new(pb::BeginReceiveFilesResponse {
            transfer_id: req.transfer_id,
            accepted: req.entries,
            ..Default::default()
        }))
    }

    async fn receive_files_chunk(
        &self,
        req: tonic::Request<pb::ReceiveFilesChunkRequest>,
    ) -> Result<tonic::Response<pb::ReceiveFilesChunkResponse>, Status> {
        let req = req.into_inner();
        let mut transfers = self.0.transfers.lock().unwrap();
        let data = transfers
            .get_mut(&req.transfer_id)
            .and_then(|t| t.data.get_mut(req.index as usize))
            .ok_or_else(|| no_transfer(&req.transfer_id))?;
        if req.offset != data.len() as u64 {
            return Err(Status::failed_precondition("offset"));
        }
        data.extend_from_slice(&req.data);
        Ok(tonic::Response::new(pb::ReceiveFilesChunkResponse {
            received_bytes: data.len() as u64,
            duplicate: false,
        }))
    }

    async fn commit_receive_files(
        &self,
        req: tonic::Request<pb::CommitReceiveFilesRequest>,
    ) -> Result<tonic::Response<pb::CommitReceiveFilesResponse>, Status> {
        let id = req.into_inner().transfer_id;
        let t = self
            .0
            .transfers
            .lock()
            .unwrap()
            .remove(&id)
            .ok_or_else(|| no_transfer(&id))?;
        let destination = format!("{}/Downloads/{}", home_of(&self.0.agent_user()), t.subdir);
        let destination = destination.trim_end_matches('/').to_string();
        let mut files = vec![];
        for (e, data) in t.entries.iter().zip(t.data) {
            if e.directory {
                continue;
            }
            let sha256 = hex::encode(Sha256::digest(&data));
            if sha256 != e.sha256 {
                return Err(Status::failed_precondition("checksum"));
            }
            // `name (n).ext` beside a file that exists, like the real one.
            let (dir, name) = e
                .relative_path
                .rsplit_once('/')
                .unwrap_or(("", &e.relative_path));
            let dir = format!("{destination}/{dir}");
            let dir = dir.trim_end_matches('/');
            let (stem, ext) = match name.rfind('.') {
                Some(i) if i > 0 => name.split_at(i),
                _ => (name, ""),
            };
            let mut path = format!("{dir}/{name}");
            let mut n = 0;
            while self.0.file(&path).is_some() {
                n += 1;
                path = format!("{dir}/{stem} ({n}){ext}");
            }
            files.push(pb::ReceivedFile {
                path: path.clone(),
                size: data.len() as u64,
                sha256,
            });
            self.0.put_file(&path, data);
        }
        Ok(tonic::Response::new(pb::CommitReceiveFilesResponse {
            destination,
            files,
            skipped: vec![],
        }))
    }

    async fn abort_receive_files(
        &self,
        req: tonic::Request<pb::AbortReceiveFilesRequest>,
    ) -> Result<tonic::Response<pb::AbortReceiveFilesResponse>, Status> {
        let id = req.into_inner().transfer_id;
        self.0.transfers.lock().unwrap().remove(&id);
        Ok(tonic::Response::new(pb::AbortReceiveFilesResponse {}))
    }
}

// ------------------------------------------------------------------ Tunnel

#[tonic::async_trait]
impl DriverService for Svc {
    async fn list_tools(
        &self,
        _: tonic::Request<pb::ListToolsRequest>,
    ) -> Result<tonic::Response<pb::ListToolsResponse>, Status> {
        Err(Status::unimplemented("mock lists no tools"))
    }

    async fn call_tool(
        &self,
        r: tonic::Request<pb::CallToolRequest>,
    ) -> Result<tonic::Response<pb::CallToolResponse>, Status> {
        let r = r.into_inner();
        let structured = self
            .0
            .drive(MockDriverCall::Tool(r.name, r.arguments_json))?;
        let structured_json =
            String::from_utf8(structured).map_err(|e| Status::internal(e.to_string()))?;
        Ok(tonic::Response::new(pb::CallToolResponse {
            structured_json,
            ..Default::default()
        }))
    }

    async fn call_sealed_tool(
        &self,
        r: tonic::Request<pb::CallSealedToolRequest>,
    ) -> Result<tonic::Response<pb::CallSealedToolResponse>, Status> {
        let sealed_result = self
            .0
            .drive(MockDriverCall::Sealed(r.into_inner().sealed_call))?;
        Ok(tonic::Response::new(pb::CallSealedToolResponse {
            sealed_result,
        }))
    }
}

#[tonic::async_trait]
impl TunnelService for Svc {
    async fn forward(
        &self,
        request: tonic::Request<pb::ForwardRequest>,
    ) -> Result<tonic::Response<pb::ForwardResponse>, Status> {
        let body = request.into_inner();
        let port = u16::try_from(body.port)
            .ok()
            .filter(|p| *p != 0)
            .ok_or_else(|| Status::invalid_argument("port must be 1-65535"))?;
        // The mock only ever relays to this host's loopback (a test server).
        if !(body.host.is_empty() || body.host == "127.0.0.1" || body.host == "localhost") {
            return Err(Status::permission_denied("mock forwards to loopback only"));
        }
        let n = self.0.next_forward.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!("fwd-{n}");
        let ticket = format!("tkt-{n}-{:08x}", rand::random::<u32>());
        let ttl = dur(&body.ttl, Duration::from_secs(600));
        let expires = std::time::SystemTime::now() + ttl;
        let since = expires
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        self.0.forwards.lock().unwrap().insert(
            ticket.clone(),
            MockForward {
                id: id.clone(),
                port,
                closed: Arc::new(tokio::sync::watch::channel(false).0),
            },
        );
        Ok(tonic::Response::new(pb::ForwardResponse {
            forward_id: id,
            ws_path: format!("{}?ticket={ticket}", cua_proto::metadata::TUNNEL_WS_PATH),
            ticket,
            expires_at: Some(pbjson_types::Timestamp {
                seconds: since.as_secs() as i64,
                nanos: since.subsec_nanos() as i32,
            }),
        }))
    }

    async fn list_forwards(
        &self,
        _: tonic::Request<pb::ListForwardsRequest>,
    ) -> Result<tonic::Response<pb::ListForwardsResponse>, Status> {
        let forwards = self
            .0
            .forwards
            .lock()
            .unwrap()
            .values()
            .map(|f| pb::ForwardInfo {
                forward_id: f.id.clone(),
                host: "127.0.0.1".into(),
                port: f.port as u32,
                ..Default::default()
            })
            .collect();
        Ok(tonic::Response::new(pb::ListForwardsResponse { forwards }))
    }

    async fn close_forward(
        &self,
        request: tonic::Request<pb::CloseForwardRequest>,
    ) -> Result<tonic::Response<pb::CloseForwardResponse>, Status> {
        let id = request.into_inner().forward_id;
        let mut forwards = self.0.forwards.lock().unwrap();
        let ticket = forwards
            .iter()
            .find(|(_, f)| f.id == id)
            .map(|(t, _)| t.clone())
            .ok_or_else(|| Status::not_found(format!("forward {id}")))?;
        if let Some(f) = forwards.remove(&ticket) {
            let _ = f.closed.send(true);
        }
        Ok(tonic::Response::new(pb::CloseForwardResponse {}))
    }

    async fn start_hotspot(
        &self,
        _: tonic::Request<pb::StartHotspotRequest>,
    ) -> Result<tonic::Response<pb::StartHotspotResponse>, Status> {
        Err(Status::unimplemented("mock: hotspot"))
    }

    async fn stop_hotspot(
        &self,
        _: tonic::Request<pb::StopHotspotRequest>,
    ) -> Result<tonic::Response<pb::StopHotspotResponse>, Status> {
        Err(Status::unimplemented("mock: hotspot"))
    }

    async fn start_exit(
        &self,
        _: tonic::Request<pb::StartExitRequest>,
    ) -> Result<tonic::Response<pb::StartExitResponse>, Status> {
        Err(Status::unimplemented("mock: exit"))
    }

    async fn stop_exit(
        &self,
        _: tonic::Request<pb::StopExitRequest>,
    ) -> Result<tonic::Response<pb::StopExitResponse>, Status> {
        Err(Status::unimplemented("mock: exit"))
    }

    async fn start_host_ports(
        &self,
        _: tonic::Request<pb::StartHostPortsRequest>,
    ) -> Result<tonic::Response<pb::StartHostPortsResponse>, Status> {
        Err(Status::unimplemented("mock: host ports"))
    }

    async fn stop_host_ports(
        &self,
        _: tonic::Request<pb::StopHostPortsRequest>,
    ) -> Result<tonic::Response<pb::StopHostPortsResponse>, Status> {
        Err(Status::unimplemented("mock: host ports"))
    }

    async fn get_hotspot_status(
        &self,
        _: tonic::Request<pb::GetHotspotStatusRequest>,
    ) -> Result<tonic::Response<pb::GetHotspotStatusResponse>, Status> {
        Err(Status::unimplemented("mock: hotspot"))
    }

    async fn start_spawn(
        &self,
        _: tonic::Request<pb::StartSpawnRequest>,
    ) -> Result<tonic::Response<pb::StartSpawnResponse>, Status> {
        Err(Status::unimplemented("mock: spawn"))
    }

    async fn stop_spawn(
        &self,
        _: tonic::Request<pb::StopSpawnRequest>,
    ) -> Result<tonic::Response<pb::StopSpawnResponse>, Status> {
        Err(Status::unimplemented("mock: spawn"))
    }

    async fn get_spawn_status(
        &self,
        _: tonic::Request<pb::GetSpawnStatusRequest>,
    ) -> Result<tonic::Response<pb::GetSpawnStatusResponse>, Status> {
        Err(Status::unimplemented("mock: spawn"))
    }

    async fn publish_share_slot(
        &self,
        _: tonic::Request<pb::PublishShareSlotRequest>,
    ) -> Result<tonic::Response<pb::PublishShareSlotResponse>, Status> {
        Err(Status::unimplemented("mock: share slots"))
    }

    async fn unpublish_share_slot(
        &self,
        _: tonic::Request<pb::UnpublishShareSlotRequest>,
    ) -> Result<tonic::Response<pb::UnpublishShareSlotResponse>, Status> {
        Err(Status::unimplemented("mock: share slots"))
    }

    async fn list_share_slots(
        &self,
        _: tonic::Request<pb::ListShareSlotsRequest>,
    ) -> Result<tonic::Response<pb::ListShareSlotsResponse>, Status> {
        Err(Status::unimplemented("mock: share slots"))
    }
}

/// Whether a fresh connection is a `GET …/tunnel` request (peeked, bounded).
async fn is_tunnel_upgrade(stream: &TcpStream) -> bool {
    let mut buf = [0u8; 1024];
    for _ in 0..50 {
        match stream.peek(&mut buf).await {
            Ok(n) if n >= 4 => {
                let head = &buf[..n];
                if !head.starts_with(b"GET ") {
                    return false;
                }
                if let Some(end) = head.windows(2).position(|w| w == b"\r\n") {
                    let line = String::from_utf8_lossy(&head[..end]);
                    let path = line.split(' ').nth(1).unwrap_or_default();
                    let path = path.split('?').next().unwrap_or_default();
                    return path.ends_with(cua_proto::metadata::TUNNEL_WS_PATH);
                }
                if n == buf.len() {
                    return false;
                }
            }
            Ok(0) | Err(_) => return false,
            Ok(_) => {}
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// Serves one `/tunnel` WebSocket like the driver: gateway checks, ticket,
/// then a byte splice to the forward's loopback port.
async fn serve_tunnel(stream: TcpStream, state: Arc<MockState>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request as WsRequest, Response as WsResponse},
    };
    let found: Arc<Mutex<Option<MockForward>>> = Arc::default();
    let slot = found.clone();
    let cb_state = state.clone();
    #[allow(clippy::result_large_err)] // tungstenite's callback signature
    let callback = move |req: &WsRequest, resp: WsResponse| -> Result<WsResponse, ErrorResponse> {
        let header = |k: &str| {
            req.headers()
                .get(k)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let full = req
            .uri()
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or_default();
        let mut attach = TunnelAttach {
            path: full.clone(),
            authorization: header("authorization"),
            env_authorization: header(crate::transport::ENV_TOKEN_HEADER),
            accepted: false,
        };
        let refuse = |status: u16, msg: &str| {
            let mut r = ErrorResponse::new(Some(msg.to_string()));
            *r.status_mut() = http::StatusCode::from_u16(status).unwrap();
            r
        };
        let verdict = (|| {
            let prefix = cb_state
                .auth
                .gateway
                .as_ref()
                .map(|g| g.prefix.clone())
                .or_else(|| cb_state.auth.prefix.clone())
                .unwrap_or_default();
            let path = req.uri().path();
            if path != format!("{prefix}{}", cua_proto::metadata::TUNNEL_WS_PATH) {
                return Err(refuse(404, "no route"));
            }
            if let Some(gw) = &cb_state.auth.gateway
                && attach.authorization.as_deref() != Some(&format!("Bearer {}", gw.bearer))
            {
                return Err(refuse(401, "gateway bearer"));
            }
            let ticket = req
                .uri()
                .query()
                .unwrap_or_default()
                .split('&')
                .find_map(|kv| kv.strip_prefix("ticket="))
                .unwrap_or_default();
            let forward = cb_state.forwards.lock().unwrap().get(ticket).cloned();
            let Some(forward) = forward else {
                return Err(refuse(401, "bad ticket"));
            };
            *slot.lock().unwrap() = Some(forward);
            Ok(())
        })();
        attach.accepted = verdict.is_ok();
        cb_state.tunnel_attaches.lock().unwrap().push(attach);
        verdict.map(|()| resp)
    };
    let Ok(ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
        return;
    };
    let Some(forward) = found.lock().unwrap().take() else {
        return;
    };
    let Ok(target) = TcpStream::connect(("127.0.0.1", forward.port)).await else {
        return;
    };
    let mut closed = forward.closed.subscribe();
    let (mut tcp_rx, mut tcp_tx) = target.into_split();
    let (mut ws_tx, mut ws_rx) = ws.split();
    let up = async {
        while let Some(Ok(message)) = ws_rx.next().await {
            match message {
                Message::Binary(data) => {
                    if tcp_tx.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = tcp_tx.shutdown().await;
    };
    let down = async {
        use futures_util::SinkExt;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match tcp_rx.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let data = bytes::Bytes::copy_from_slice(&buf[..n]);
                    if ws_tx.send(Message::Binary(data)).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = ws_tx.send(Message::Close(None)).await;
    };
    tokio::select! {
        _ = async { tokio::join!(up, down) } => {}
        _ = closed.wait_for(|c| *c) => {}
    }
}

// ----------------------------------------------------------------- CutProxy

/// A loopback TCP proxy that can sever all live connections once a byte
/// budget (client→server) is spent, to simulate a network drop.
pub struct CutProxy {
    /// Proxy address.
    pub addr: SocketAddr,
    budget: Arc<AtomicU64>,
    armed: Arc<AtomicBool>,
    /// Number of cuts performed.
    pub cuts: Arc<AtomicU64>,
    kill: Arc<Notify>,
}

impl CutProxy {
    /// Proxies to `upstream`.
    pub async fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let budget = Arc::new(AtomicU64::new(0));
        let armed = Arc::new(AtomicBool::new(false));
        let cuts = Arc::new(AtomicU64::new(0));
        let kill = Arc::new(Notify::new());
        let (b, a, c, k) = (budget.clone(), armed.clone(), cuts.clone(), kill.clone());
        tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    return;
                };
                let (b, a, c, k) = (b.clone(), a.clone(), c.clone(), k.clone());
                tokio::spawn(async move {
                    let Ok(server) = TcpStream::connect(upstream).await else {
                        return;
                    };
                    let _ = client.set_nodelay(true);
                    let _ = server.set_nodelay(true);
                    let (mut cr, mut cw) = client.into_split();
                    let (mut sr, mut sw) = server.into_split();
                    let up = async {
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let mut buf = vec![0u8; 64 * 1024];
                        loop {
                            let n = cr.read(&mut buf).await?;
                            if n == 0 {
                                return Ok::<_, std::io::Error>(());
                            }
                            if a.load(Ordering::SeqCst) {
                                let left = b.fetch_sub(n as u64, Ordering::SeqCst);
                                if left <= n as u64 && a.swap(false, Ordering::SeqCst) {
                                    c.fetch_add(1, Ordering::SeqCst);
                                    k.notify_waiters();
                                    return Ok(());
                                }
                            }
                            sw.write_all(&buf[..n]).await?;
                        }
                    };
                    let down = tokio::io::copy(&mut sr, &mut cw);
                    tokio::select! {
                        _ = up => {}
                        _ = down => {}
                        _ = k.notified() => {}
                    }
                });
            }
        });
        Self {
            addr,
            budget,
            armed,
            cuts,
            kill,
        }
    }

    /// Severs every connection once `bytes` more client→server bytes pass.
    pub fn cut_after(&self, bytes: u64) {
        self.budget.store(bytes, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Severs every live connection now.
    pub fn cut_now(&self) {
        self.cuts.fetch_add(1, Ordering::SeqCst);
        self.kill.notify_waiters();
    }

    /// `http://127.0.0.1:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

// --------------------------------------------------------------- FaultProxy

/// What a [`FaultProxy`] does to the traffic through it. Switched at run
/// time with [`FaultProxy::set`]; live connections follow the new fault from
/// their next chunk.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fault {
    /// Carries everything.
    Pass,
    /// Holds every chunk, both ways, this long (a slow, far link).
    Latency(Duration),
    /// At most this many bytes per second, both ways (a thin link).
    Bandwidth(u64),
    /// Each chunk, with probability `p`, is held for `stall` first (a lossy
    /// link: TCP waits out a retransmission).
    Lossy {
        /// Probability, 0 to 1.
        p: f64,
        /// How long a lost chunk waits.
        stall: Duration,
    },
    /// Accepts connections and never carries or answers anything (a
    /// computer that went to sleep, a black-holed route).
    Blackhole,
    /// Accepts connections and closes them at once.
    Reset,
    /// Carries requests to the server but never one byte back (a half-open
    /// connection).
    HalfOpen,
}

/// A loopback TCP proxy that injects a [`Fault`] in front of `upstream`,
/// for chaos tests: slow, thin, lossy, unresponsive or half-open links.
pub struct FaultProxy {
    /// Proxy address.
    pub addr: SocketAddr,
    fault: Arc<Mutex<Fault>>,
    accepted: Arc<AtomicU64>,
}

impl FaultProxy {
    /// Proxies to `upstream`, carrying everything until [`Self::set`].
    pub async fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let fault = Arc::new(Mutex::new(Fault::Pass));
        let accepted = Arc::new(AtomicU64::new(0));
        let (f, n) = (fault.clone(), accepted.clone());
        tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    return;
                };
                n.fetch_add(1, Ordering::SeqCst);
                let f = f.clone();
                tokio::spawn(async move {
                    let now = *f.lock().unwrap();
                    match now {
                        Fault::Reset => return,
                        Fault::Blackhole => {
                            // Held open, never read or answered, until the
                            // client gives up.
                            let mut client = client;
                            let mut sink = [0u8; 1];
                            use tokio::io::AsyncReadExt;
                            loop {
                                tokio::time::sleep(Duration::from_secs(3600)).await;
                                if client.read(&mut sink).await.unwrap_or(0) == 0 {
                                    return;
                                }
                            }
                        }
                        _ => {}
                    }
                    let Ok(server) = TcpStream::connect(upstream).await else {
                        return;
                    };
                    let _ = client.set_nodelay(true);
                    let _ = server.set_nodelay(true);
                    let (cr, cw) = client.into_split();
                    let (sr, sw) = server.into_split();
                    tokio::select! {
                        _ = Self::pipe(cr, sw, f.clone(), false) => {}
                        _ = Self::pipe(sr, cw, f.clone(), true) => {}
                    }
                });
            }
        });
        Self {
            addr,
            fault,
            accepted,
        }
    }

    async fn pipe(
        mut from: tokio::net::tcp::OwnedReadHalf,
        mut to: tokio::net::tcp::OwnedWriteHalf,
        fault: Arc<Mutex<Fault>>,
        downstream: bool,
    ) -> std::io::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = from.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            let now = *fault.lock().unwrap();
            match now {
                Fault::Pass => {}
                Fault::Latency(d) => tokio::time::sleep(d).await,
                Fault::Bandwidth(bps) => {
                    let secs = n as f64 / bps.max(1) as f64;
                    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                }
                Fault::Lossy { p, stall } => {
                    if rand::random::<f64>() < p {
                        tokio::time::sleep(stall).await;
                    }
                }
                // Took effect after this connection opened: it goes quiet.
                Fault::Blackhole | Fault::Reset => {
                    if now == Fault::Reset {
                        return Ok(());
                    }
                    std::future::pending::<()>().await;
                }
                Fault::HalfOpen if downstream => continue,
                Fault::HalfOpen => {}
            }
            to.write_all(&buf[..n]).await?;
        }
    }

    /// Switches the fault.
    pub fn set(&self, fault: Fault) {
        *self.fault.lock().unwrap() = fault;
    }

    /// Connections accepted so far (a retry storm shows here).
    pub fn accepted(&self) -> u64 {
        self.accepted.load(Ordering::SeqCst)
    }

    /// `http://127.0.0.1:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}
