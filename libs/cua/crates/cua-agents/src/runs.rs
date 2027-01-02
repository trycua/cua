//! Agent runs inside one sandbox.
//!
//! A run is one detached cua-spacesd process (tag `cua-agent/<run>`) that
//! installs what the harness needs, then runs the ACP runner
//! (`runner/acp-runner.mjs`), which drives the harness's ACP agent. Every
//! fact about a run is a file under `$HOME/.cua/agents/<run>/` in the guest,
//! so a run outlives the client that started it, and any client can list,
//! read, continue or stop it later:
//!
//! | file            | written by | what                                         |
//! |-----------------|------------|----------------------------------------------|
//! | `meta.json`     | SDK        | harness, prompt, cwd, created_at, label      |
//! | `run.json`      | SDK        | what the runner runs (no secrets)            |
//! | `secrets.json`  | SDK        | env for the agent only, mode 0600            |
//! | `launch.sh`     | SDK        | install, clone, then `exec` the runner       |
//! | `events.jsonl`  | runner     | the normalized event log ([`crate::events`]) |
//! | `state.json`    | runner     | status, turn, ACP session id                 |
//! | `inbox/*.json`  | SDK        | follow-ups, interrupts, stop                 |
//!
//! The run directory is created with umask 077. Secrets never reach
//! `run.json`, `meta.json`, argv, or the event log (the runner redacts them).

use crate::events::{self, AgentEvent, EventPage};
use crate::harness::{self, Endpoint, Harness};
use crate::{Error, Result, installables, quote};
use cua_spacesd_client::{Command, DownloadOptions, SpacesdClient, UploadOptions, pb};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Run records directory under the guest user's home.
pub const RUNS_DIR: &str = ".cua/agents";
/// Tag prefix of run processes.
pub const TAG_PREFIX: &str = "cua-agent/";
/// The runner, uploaded into the guest.
pub const RUNNER: &str = include_str!("../runner/acp-runner.mjs");
/// The host bridge pipe (stdio MCP server of persistent agents), uploaded
/// into the guest.
pub const BRIDGE: &str = include_str!("../runner/bridge.mjs");
/// Persistent agent homes, under the guest user's home (`<home>/<name>`).
pub const HOMES_DIR: &str = "cua-volume/agents";
/// The bridge directory inside a run directory.
pub const BRIDGE_DIR: &str = "bridge";
/// The MCP server name of the host bridge.
pub const BRIDGE_SERVER: &str = "cua";
/// The variable a copied Codex ChatGPT sign-in (`auth.json`) travels as.
pub const CODEX_AUTH_ENV: &str = "CODEX_AUTH_JSON";
/// Largest events page read at once.
pub const PAGE_BYTES: u64 = 512 * 1024;
/// How much of a run's log [`Agents::result`] reads.
const ALL_EVENTS_BYTES: u64 = 8 * 1024 * 1024;
/// The most read of a run's own JSON files (`run.json`, `meta.json`,
/// `state.json`) and of a sign-in file. The computer can write anything
/// there, and this process holds it in memory.
const RECORD_BYTES: u64 = 16 * 1024 * 1024;
/// How long [`Agents::wait`] keeps asking a computer that does not answer.
const WAIT_UNREACHABLE: Duration = Duration::from_secs(60);
const RS: &str = "\x1e--cua--\x1e";

/// An MCP server the agent gets for the run (ACP `session/new`
/// `mcpServers`): remote over HTTP, or a stdio command in the sandbox.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServer {
    pub name: String,
    /// `http(s)://` URL (streamable HTTP).
    #[serde(default)]
    pub url: Option<String>,
    /// Header values are secrets: they travel in `secrets.json`.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// A command in the sandbox (stdio), instead of `url`.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// The keys of a map whose values are secrets, for `Debug`.
pub(crate) struct Names<'a>(pub(crate) &'a BTreeMap<String, String>);

impl std::fmt::Debug for Names<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.0.keys().map(|k| (k, "[redacted]")))
            .finish()
    }
}

impl std::fmt::Debug for McpServer {
    /// The names in `headers` and `env`, never the values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServer")
            .field("name", &self.name)
            .field("url", &self.url.as_deref().map(without_credentials))
            .field("headers", &Names(&self.headers))
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &Names(&self.env))
            .finish()
    }
}

/// `url` without the `user:password@` or `token@` it may carry.
fn without_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..end].rfind('@') {
        Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// A file attached to the first prompt, uploaded into the run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attachment {
    /// File name inside the run's `attachments/` directory.
    pub name: String,
    pub bytes: Vec<u8>,
}

/// How long a run waits for its next prompt before it exits, unless the
/// caller says otherwise.
pub const DEFAULT_IDLE_EXIT_SECS: u32 = 1800;

/// The longest an install may take: a wait for another one that holds the
/// same lock (30 minutes at most) and the install itself.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// How long a runner that has recorded its end may take to go. It gives the
/// agent 3 seconds to stop and exits by itself about a second later.
const RUNNER_EXIT_WAIT: Duration = Duration::from_secs(10);

/// How long a runner may take to read a message. It looks every 200 ms,
/// during a turn too.
const MESSAGE_TAKEN_WAIT: Duration = Duration::from_secs(5);

/// The most of an install's line that is kept; a longer one is no progress
/// report.
const LINE_MAX: usize = 64 * 1024;

/// The newest progress reports of an install that are kept. A real one makes
/// a few for each tool.
const PROGRESS_MAX: usize = 1000;

/// Splits output that arrives in pieces into its lines.
#[derive(Default)]
struct Lines {
    part: Vec<u8>,
}

impl Lines {
    /// The lines `data` completed. A character split between two pieces
    /// stays whole.
    fn push(&mut self, data: &[u8]) -> Vec<String> {
        let mut out = vec![];
        for piece in data.split_inclusive(|b| *b == b'\n') {
            let room = LINE_MAX.saturating_sub(self.part.len());
            self.part.extend_from_slice(&piece[..piece.len().min(room)]);
            if piece.ends_with(b"\n") {
                out.push(String::from_utf8_lossy(&self.part).into_owned());
                self.part.clear();
            }
        }
        out
    }
}

/// Options for [`Agents::start`]. Everything is optional.
#[derive(Clone, Default)]
pub struct RunOptions {
    /// Working directory (default: the run's own `work/`).
    pub cwd: Option<String>,
    /// Clone this repository into the working directory first (in the
    /// sandbox, so it survives a disconnect).
    pub repo: Option<String>,
    /// Branch or tag for `repo`.
    pub branch: Option<String>,
    /// Files for the first prompt (ACP `resource_link`s).
    pub files: Vec<Attachment>,
    /// Env for the agent only: API keys and tokens (`ANTHROPIC_API_KEY`, ...).
    pub env: BTreeMap<String, String>,
    /// Extra MCP servers.
    pub mcp_servers: Vec<McpServer>,
    /// Give the agent the sandbox's own MCP (cua-driver through cua-spacesd).
    /// Default true when the guest serves one.
    pub sandbox_mcp: Option<bool>,
    /// Copy the cua skills into the harness's skills directory. Default true.
    pub skills: Option<bool>,
    /// A custom model endpoint.
    pub endpoint: Option<Endpoint>,
    /// Model id (also applied without an endpoint where the harness allows).
    pub model: Option<String>,
    /// Reasoning level (`low`, `medium`, `high`, `xhigh`, `max`) for the harnesses that take one;
    /// see [`harness::apply_effort`].
    pub effort: Option<String>,
    /// Install what the harness needs. Default true.
    pub install: Option<bool>,
    /// Exit (resumably) once the queue is empty: fire-and-forget batch runs.
    pub exit_when_idle: bool,
    /// Exit after this long without a prompt. Default `DEFAULT_IDLE_EXIT_SECS` (30 minutes).
    pub idle_exit_secs: Option<u32>,
    /// A label for listings.
    pub label: Option<String>,
    /// Run as the persistent agent with this name: harness memory lives in
    /// its home (`<guest home>/cua-volume/agents/<name>`, see
    /// [`crate::harness::memory_dir`]) and the working directory defaults to
    /// `<agent home>/work`. The caller moves the home in and out.
    pub home: Option<String>,
    /// The home's guest directory when it is not the default: the agent's
    /// folder on the Space's mounted Cua Volume, which needs no moving.
    /// Used with `home`.
    pub home_dir: Option<String>,
    /// Give the agent the host bridge (MCP server `cua`: a pipe the host
    /// answers as the persistent agent, see `runner/bridge.mjs`).
    pub bridge: bool,
    /// Make the run durable (see [`crate::durable`]): an epoch-fenced
    /// journal, a tool ledger, resume with a recovery note. Implies
    /// `exit_when_idle`.
    pub durable: Option<crate::durable::DurableOptions>,
    /// Hermes's `config.yaml`, generated from the person's connections
    /// (names the provider and model, no secrets): Hermes starts from it, not
    /// from the guest's own setup. Ignored for other harnesses and with an
    /// endpoint.
    /// For persistent Hermes, supplied settings update the saved config;
    /// unrelated settings and an existing `model.context_length` remain.
    /// Routing and fallbacks still come from the connection. Unchanged YAML
    /// nodes retain their scalar spelling and comments; edited sections may
    /// be reformatted when inherited settings need to be made explicit.
    pub hermes_config: Option<String>,
    /// Continue this session of the harness's own (Claude Code, Codex or
    /// Hermes keep it on the computer the run is on) instead of opening a
    /// new one: the runner asks the agent to reload it (ACP `session/resume`
    /// or `session/load`). Not with `durable`, which keeps its own session.
    pub resume_session: Option<String>,
    /// With `resume_session`: the earlier conversation as text, put before
    /// the first prompt only when the agent cannot reload the session.
    pub resume_context: Option<String>,
}

impl std::fmt::Debug for RunOptions {
    /// What a log needs to tell runs apart: the names in `env`, never the
    /// values, and no file contents.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let files: Vec<&str> = self.files.iter().map(|a| a.name.as_str()).collect();
        f.debug_struct("RunOptions")
            .field("cwd", &self.cwd)
            .field("repo", &self.repo.as_deref().map(without_credentials))
            .field("branch", &self.branch)
            .field("files", &files)
            .field("env", &Names(&self.env))
            .field("mcp_servers", &self.mcp_servers)
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("exit_when_idle", &self.exit_when_idle)
            .field("label", &self.label)
            .field("home", &self.home)
            .field("durable", &self.durable.as_ref().map(|d| d.epoch))
            .field("resume_session", &self.resume_session)
            .finish_non_exhaustive()
    }
}

/// The most of `resume_context` a run takes.
pub const RESUME_CONTEXT_MAX: usize = 32 * 1024;

/// `run.json`'s `resume`: the agent's own session to reload, and the
/// context for when it can't be.
fn resume_section(opts: &RunOptions) -> Result<Value> {
    let Some(id) = opts.resume_session.as_deref() else {
        return Ok(Value::Null);
    };
    let valid = !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        return Err(Error::Invalid(format!(
            "resume_session: {id:?} is not a session id"
        )));
    }
    if opts.durable.is_some() {
        return Err(Error::Invalid(
            "resume_session: a durable run keeps its own session".into(),
        ));
    }
    let context = opts
        .resume_context
        .as_deref()
        .filter(|c| !c.trim().is_empty());
    if context.is_some_and(|c| c.len() > RESUME_CONTEXT_MAX) {
        return Err(Error::Invalid(format!(
            "resume_context: at most {RESUME_CONTEXT_MAX} bytes"
        )));
    }
    Ok(json!({"sessionId": id, "context": context}))
}

/// `s` as it goes between the quotes of a JSON string.
fn json_inner(s: &str) -> String {
    let quoted = Value::from(s).to_string();
    quoted[1..quoted.len() - 1].to_string()
}

/// `meta.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunMeta {
    pub run_id: String,
    pub harness: String,
    pub prompt: String,
    pub cwd: String,
    /// Unix seconds.
    pub created_at: f64,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    /// The persistent agent this run belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    /// A hash of the credentials this run was started with
    /// ([`credential_hash`]; never the values). A caller that would start
    /// the run with different ones restarts it instead of reusing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cred_hash: Option<String>,
}

/// Whether the forwarded Codex `auth.json` should replace the guest's: the
/// guest has none, or its own copy is older (`last_refresh`, UTC) or
/// unreadable. A guest copy that is as new, or newer (Codex refreshed it in
/// the Space), is kept.
fn codex_auth_replaces(forwarded: &str, existing: &[u8]) -> bool {
    if existing.iter().all(u8::is_ascii_whitespace) {
        return true;
    }
    let stamp = |v: &Value| {
        v.get("last_refresh")
            .and_then(Value::as_str)
            .map(|t| t.chars().take(19).collect::<String>())
            .filter(|t| t.len() == 19)
    };
    let new = serde_json::from_str::<Value>(forwarded)
        .ok()
        .and_then(|v| stamp(&v));
    let old = serde_json::from_slice::<Value>(existing)
        .ok()
        .and_then(|v| stamp(&v));
    match (new, old) {
        (Some(n), Some(o)) => n > o,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// A hash of the credentials in `env` (the names and values of the keys
/// `harness` reads, nothing else). Equal when the same credentials would be
/// forwarded, so a run started with older ones can be told from a fresh
/// start. Reveals nothing about the values.
pub fn credential_hash(harness: &str, env: &BTreeMap<String, String>) -> String {
    use sha2::{Digest, Sha256};
    let keys: &[&str] = harness::harness(harness).map(|h| h.keys).unwrap_or(&[]);
    let mut h = Sha256::new();
    for (k, v) in env {
        if keys.contains(&k.as_str()) || k == CODEX_AUTH_ENV {
            h.update(k.as_bytes());
            h.update([0]);
            h.update(v.as_bytes());
            h.update([0]);
        }
    }
    hex::encode(&h.finalize()[..12])
}

/// One status vocabulary for every harness. `idle` means "no turn is
/// running and a follow-up is accepted" (a runner that exited is restarted
/// and resumes its ACP session).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Installing, starting, or a turn is running.
    Running,
    /// Waiting for a follow-up.
    Idle,
    /// The run failed (install, auth, or the agent could not start).
    Failed,
    /// The process is gone without recording why.
    Crashed,
    /// The sandbox could not be read. Never a guess.
    Unknown,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Running => "running",
            RunStatus::Idle => "idle",
            RunStatus::Failed => "failed",
            RunStatus::Crashed => "crashed",
            RunStatus::Unknown => "unknown",
        }
    }
}

/// Whether a follow-up sent now starts the next turn: the run waits for
/// one (`idle`, including a runner that exited cleanly), or its process is
/// gone and [`Agents::send`] restarts it to resume the session (`crashed`,
/// `failed`). Not while a turn is running: `agent_message` would queue it
/// behind that turn (or, with `force`, cancel the turn), and a client that
/// opens a new turn on delivery would mix the two. Not when the run could
/// not be read. This is the one rule; SDKs and apps read the published
/// `accepts_message` instead of deriving it from `status`.
pub fn accepts_message(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Idle | RunStatus::Crashed | RunStatus::Failed
    )
}

/// A run, as read from the sandbox.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RunInfo {
    pub run_id: String,
    pub harness: Option<String>,
    pub status: RunStatus,
    /// Finer grain: `installing`, `starting`, `working`, `waiting`,
    /// `exited`, `failed`, `crashed`, `unknown`.
    pub phase: String,
    pub reason: String,
    pub turn: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Is the run's process alive? `None`: could not tell.
    pub alive: Option<bool>,
    pub accepts_message: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<RunMeta>,
}

/// What a finished (or current) turn produced.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RunResult {
    pub run_id: String,
    pub status: RunStatus,
    pub turn: u32,
    /// The agent's messages in the last turn, joined.
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Tool calls in the last turn.
    pub tool_calls: u32,
}

/// A file the run changed or created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Artifact {
    pub path: String,
    pub size: u64,
    /// Unix milliseconds.
    pub modified_ms: u64,
}

/// What [`Agents::start`] returns.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Started {
    pub run_id: String,
    pub harness: String,
    pub process_tag: String,
    pub cwd: String,
    pub run_dir: String,
    /// Every preparation step that could not be completed, named.
    pub notes: Vec<String>,
}

/// The guest's own MCP endpoint (cua-spacesd `/mcp`, cua-driver tools).
#[derive(Clone, PartialEq, Eq)]
pub struct SpacesdMcp {
    pub url: String,
    pub token: Option<String>,
}

impl std::fmt::Debug for SpacesdMcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpacesdMcp")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Header naming the agent run on the guest MCP: cua-spacesd keys the
/// cua-driver session (and so the agent cursor) by it, so every MCP session
/// the harness opens during the run is one cursor.
pub const AGENT_SESSION_HEADER: &str = "X-Cua-Agent-Session";

impl SpacesdMcp {
    /// The `cua-driver` MCP server of run `run_id`.
    pub fn server_for(&self, run_id: &str) -> McpServer {
        let mut headers = BTreeMap::new();
        if let Some(t) = &self.token {
            headers.insert("Authorization".into(), format!("Bearer {t}"));
        }
        headers.insert(AGENT_SESSION_HEADER.into(), run_id.to_owned());
        McpServer {
            name: "cua-driver".into(),
            url: Some(self.url.clone()),
            headers,
            ..Default::default()
        }
    }
}

/// Agent runs in one sandbox.
#[derive(Clone)]
pub struct Agents {
    guest: SpacesdClient,
    home: String,
    spacesd_mcp: Option<SpacesdMcp>,
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn valid_run_id(run_id: &str) -> Result<()> {
    if run_id.is_empty()
        || run_id.len() > 64
        || !run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(Error::Invalid(format!("not a run id: {run_id:?}")));
    }
    Ok(())
}

/// A command on the computer that did not succeed, in plain words. One
/// stopped at its `timeout` has no exit code, which used to reach the
/// person as "guest command failed (None)".
pub fn guest_command_failed(
    status: &cua_spacesd_client::ExitStatus,
    stderr: &str,
    timeout: Duration,
) -> String {
    let stderr = stderr.trim();
    let error = status.error.as_deref().filter(|e| !e.trim().is_empty());
    let mut msg = match (status.code, error, status.signal_name.as_deref()) {
        (Some(c), _, _) => format!("a step on the computer failed (exit code {c})"),
        (None, _, _) if status.timed_out => format!(
            "a step on the computer didn't finish within {} s, so it was stopped",
            timeout.as_secs()
        ),
        (None, Some(e), _) => format!("a step on the computer couldn't run ({})", e.trim()),
        (None, None, Some(sig)) => format!("a step on the computer was stopped (SIG{sig})"),
        (None, None, None) => format!(
            "a step on the computer was stopped before it finished (it had {} s)",
            timeout.as_secs()
        ),
    };
    if !stderr.is_empty() {
        msg.push_str(": ");
        msg.push_str(stderr);
    }
    msg
}

/// Whether `path` is on the Cua Volume mount (`/volume` in a Linux Space,
/// `~/Cua Volume` on a Mac).
pub fn on_volume(path: &str) -> bool {
    path == "/volume" || path.starts_with("/volume/") || path.contains("/Cua Volume")
}

/// The agent's folders could not be made at start: `home` is its home (or
/// working folder) and `e` what the computer said.
fn folders_failed(home: &str, e: Error) -> Error {
    let why = e.to_string();
    if on_volume(home) {
        return Error::Step(format!(
            "Couldn't open the agent's folder on Cua Volume ({home}). Cua Volume isn't answering \
             on this computer, usually because sync with your other computers is stalled. \
             Try again in a minute. Details: {why}"
        ));
    }
    Error::Step(format!(
        "Couldn't create the agent's folders on this computer ({home}). Details: {why}"
    ))
}

/// A persistent agent name (the Cua Volume rule): 1 to 63 of `[a-z0-9._-]`,
/// starting with a letter or digit.
pub fn valid_home_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        })
}

/// Whether [`Agents::start`] must look for a credential in the guest: not
/// when the caller passed one of the harness's keys, nor with a custom
/// endpoint (a proxy may need none). Hermes's generated connection config
/// can also name a keyless endpoint, before its file is written to the guest.
fn needs_probe(h: &Harness, opts: &RunOptions) -> bool {
    opts.endpoint.is_none()
        && !(h.id == "hermes" && opts.hermes_config.is_some())
        && !h
            .keys
            .iter()
            .any(|k| opts.env.get(*k).is_some_and(|v| !v.is_empty()))
}

/// Decides on the guest probe's output ([`Harness::auth_probe`]; `None`
/// when it could not run): refused when no credential was found, nothing
/// otherwise. The refusal is typed (`needs_connect`, see [`crate::failure`]).
fn credential_check(h: &Harness, probe: Option<&str>) -> Result<Option<String>> {
    if probe.map(str::trim) != Some(harness::PROBE_NONE) {
        return Ok(None);
    }
    match h.logins {
        // Every harness lists the files of its own setup now; `None` stays
        // for one added without them, which only gets a note.
        None => Ok(Some(format!(
            "no provider key reached this run; unless {} is configured inside the Space it fails with \"Authentication required\": {}",
            h.name,
            h.auth_hint()
        ))),
        Some(_) => Err(Error::NoCredential(h.missing_credential())),
    }
}

pub(crate) fn valid_env_name(k: &str) -> Result<()> {
    if k.is_empty()
        || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || k.as_bytes()[0].is_ascii_digit()
    {
        return Err(Error::Invalid(format!("not an env var name: {k:?}")));
    }
    Ok(())
}

/// The run's status from its state file and process liveness.
pub fn classify(state: &Value, alive: Option<bool>) -> (RunStatus, String, String) {
    let st = state.get("status").and_then(Value::as_str).unwrap_or("");
    let err = state.get("error").and_then(Value::as_str);
    match (st, alive) {
        (_, None) => (
            RunStatus::Unknown,
            "unknown".into(),
            "could not tell whether the run's process is alive".into(),
        ),
        ("failed", _) => (
            RunStatus::Failed,
            "failed".into(),
            format!("the run failed: {}", err.unwrap_or("see the event log")),
        ),
        ("exited", _) => (
            RunStatus::Idle,
            "exited".into(),
            "the runner exited cleanly; a follow-up restarts it and resumes the session".into(),
        ),
        ("installing", Some(true)) => (
            RunStatus::Running,
            "installing".into(),
            "installing the harness".into(),
        ),
        ("starting", Some(true)) | ("", Some(true)) => (
            RunStatus::Running,
            "starting".into(),
            "starting the agent".into(),
        ),
        ("running", Some(true)) => (
            RunStatus::Running,
            "working".into(),
            "a turn is running".into(),
        ),
        ("idle", Some(true)) => (
            RunStatus::Idle,
            "waiting".into(),
            "waiting for a follow-up".into(),
        ),
        ("", Some(false)) => (
            RunStatus::Crashed,
            "crashed".into(),
            "the run's process is gone and it recorded no state".into(),
        ),
        (_, Some(false)) => (
            RunStatus::Crashed,
            "crashed".into(),
            format!("the run's process is gone while it was {st}"),
        ),
        (other, Some(true)) => (
            RunStatus::Running,
            other.into(),
            format!("the run is {other}"),
        ),
    }
}

impl Agents {
    /// Agent runs over `guest`. Reads the guest user's home once and finds
    /// the guest's own MCP endpoint (handed to every run unless it opts
    /// out), authenticated with `guest`'s token.
    pub async fn new(guest: SpacesdClient) -> Result<Agents> {
        let out = guest
            .run(Command::shell("printf %s \"$HOME\"").timeout(Duration::from_secs(30)))
            .await?;
        let home = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if home.is_empty() || !home.starts_with('/') {
            return Err(Error::Unsupported(
                "agent runs need a POSIX guest with a home directory".into(),
            ));
        }
        let token = guest.token().map(str::to_string);
        Ok(Agents {
            guest,
            home,
            spacesd_mcp: None,
        }
        .with_guest_mcp(token)
        .await)
    }

    /// Discovers the guest's own MCP endpoint (loopback in the guest) and
    /// hands it to every run unless a run opts out. `token` is the spacesd
    /// env token, sent as a bearer header (through `secrets.json`).
    pub async fn with_guest_mcp(mut self, token: Option<String>) -> Self {
        let path = self
            .guest
            .capabilities()
            .await
            .ok()
            .and_then(|c| c.side_channels)
            .map(|s| s.mcp_http_path)
            .filter(|p| !p.is_empty());
        if let Some(path) = path {
            let port = self
                .sh(
                    "printf %s \"${CUA_ENV_PORT:-3211}\"",
                    Duration::from_secs(30),
                )
                .await
                .ok()
                .and_then(|s| s.trim().parse::<u16>().ok())
                .unwrap_or(cua_proto::SPACESD_DEFAULT_PORT);
            self.spacesd_mcp = Some(SpacesdMcp {
                url: format!("http://127.0.0.1:{port}{path}"),
                token: token.filter(|t| !t.is_empty()),
            });
        }
        self
    }

    /// Sets the guest MCP endpoint explicitly.
    pub fn spacesd_mcp(mut self, mcp: Option<SpacesdMcp>) -> Self {
        self.spacesd_mcp = mcp;
        self
    }

    /// The guest user's home.
    pub fn home(&self) -> &str {
        &self.home
    }

    /// Guest directory of persistent agent `name`'s home.
    pub fn agent_home_dir(&self, name: &str) -> String {
        format!("{}/{HOMES_DIR}/{name}", self.home.trim_end_matches('/'))
    }

    /// Guest directory of `run_id`.
    pub fn run_dir(&self, run_id: &str) -> String {
        format!("{}/{RUNS_DIR}/{run_id}", self.home.trim_end_matches('/'))
    }

    async fn sh(&self, script: &str, timeout: Duration) -> Result<String> {
        let out = self
            .guest
            .run(Command::shell(script).timeout(timeout))
            .await?;
        if !out.status.success() {
            return Err(Error::Step(guest_command_failed(
                &out.status,
                &String::from_utf8_lossy(&out.stderr),
                timeout,
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    async fn write(&self, path: &str, bytes: impl Into<Vec<u8>>, mode: u32) -> Result<()> {
        self.guest
            .upload(
                path,
                bytes.into(),
                UploadOptions {
                    mode: pb::WriteMode::Overwrite,
                    create_parents: true,
                    permissions: mode,
                    ..Default::default()
                },
            )
            .await?;
        Ok(())
    }

    async fn read(&self, path: &str, offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        let mut buf = vec![];
        match self
            .guest
            .download_with(
                path,
                DownloadOptions {
                    offset,
                    length,
                    ..Default::default()
                },
                &mut buf,
            )
            .await
        {
            Ok(_) => Ok(Some(buf)),
            Err(cua_spacesd_client::Error::PathNotFound(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The whole of a small file, refused when it is over [`RECORD_BYTES`].
    async fn read_record(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let bytes = self.read(path, 0, RECORD_BYTES + 1).await?;
        if bytes
            .as_ref()
            .is_some_and(|b| b.len() as u64 > RECORD_BYTES)
        {
            return Err(Error::Guest(format!(
                "{path} is over {} MB",
                RECORD_BYTES / (1024 * 1024)
            )));
        }
        Ok(bytes)
    }

    /// Installs `ids` (and their dependencies) now, reporting progress.
    pub async fn ensure(
        &self,
        ids: &[&str],
        progress: impl FnMut(&installables::Progress) + Send,
    ) -> Result<Vec<installables::Progress>> {
        self.run_install(installables::script(ids)?, progress).await
    }

    /// Puts only the OS packages of `ids` in place (see
    /// [`installables::deps_script`]), for a caller that stages the
    /// archives meanwhile; [`Agents::ensure`] then finds them.
    pub async fn ensure_os_packages(
        &self,
        ids: &[&str],
        progress: impl FnMut(&installables::Progress) + Send,
    ) -> Result<Vec<installables::Progress>> {
        self.run_install(installables::deps_script(ids)?, progress)
            .await
    }

    /// The agent's own sign-in on this computer ([`crate::remote_login`]):
    /// where it stands, or start it, hand it the pasted code, or stop it.
    /// `after_refusal`: the agent's last run here was refused its sign-in.
    /// Starting installs the agent first when it is missing, then waits up to
    /// 20 seconds for the link; a pasted code waits up to 20 seconds for the
    /// answer.
    pub async fn sign_in(
        &self,
        harness: &str,
        action: crate::remote_login::Action,
        after_refusal: bool,
    ) -> Result<crate::remote_login::LoginState> {
        use crate::remote_login::{self as rl, Action, LoginState};
        let h = harness::harness(harness)
            .filter(|h| rl::supported(h.id))
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "{harness} has no sign-in Cua can start on the computer (claude-code, openai-codex do)"
                ))
            })?;
        let status = || async {
            let out = self
                .sh(&rl::status_script(h), Duration::from_secs(30))
                .await?;
            Ok::<_, Error>(rl::decide(h.id, &rl::parse_probe(&out), after_refusal))
        };
        let wait_for = |done: fn(&LoginState) -> bool| async move {
            let mut last = status().await?;
            for _ in 0..40 {
                if done(&last) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                last = status().await?;
            }
            Ok::<_, Error>(last)
        };
        match action {
            Action::Status => status().await,
            Action::Start => {
                if !self.tools_in_place(h).await {
                    self.ensure(h.installs, |_| {}).await?;
                }
                let script = rl::start_script(h).expect("supported");
                self.sh(&script, Duration::from_secs(30)).await?;
                wait_for(|s| !matches!(s, LoginState::SigningIn { url: None, .. })).await
            }
            Action::Code(code) => {
                if code.trim().is_empty() || code.len() > 4096 {
                    return Err(Error::Invalid(
                        "paste the code the sign-in page shows".into(),
                    ));
                }
                self.sh(&rl::code_script(h, &code), Duration::from_secs(30))
                    .await?;
                wait_for(|s| !matches!(s, LoginState::SigningIn { .. })).await
            }
            Action::Cancel => {
                self.sh(&rl::cancel_script(h), Duration::from_secs(30))
                    .await?;
                status().await
            }
        }
    }

    /// The guest's spacesd client.
    pub fn guest(&self) -> &SpacesdClient {
        &self.guest
    }

    async fn run_install(
        &self,
        script: String,
        mut progress: impl FnMut(&installables::Progress) + Send,
    ) -> Result<Vec<installables::Progress>> {
        let mut h = self
            .guest
            .spawn(
                Command::new("/bin/sh")
                    .arg("-c")
                    .arg(script)
                    .timeout(INSTALL_TIMEOUT),
            )
            .await?;
        let mut seen = VecDeque::new();
        let mut lines = Lines::default();
        let mut stderr = String::new();
        let mut exit = None;
        // Bounded: an install ends or the guest stops it.
        loop {
            match h.next_event().await? {
                Some(cua_spacesd_client::ProcessEvent::Stdout { data, .. }) => {
                    for line in lines.push(&data) {
                        if let Some(p) = installables::Progress::parse(&line) {
                            progress(&p);
                            if seen.len() == PROGRESS_MAX {
                                seen.pop_front();
                            }
                            seen.push_back(p);
                        }
                    }
                }
                Some(cua_spacesd_client::ProcessEvent::Stderr { data, .. }) => {
                    if stderr.len() < 8192 {
                        stderr.push_str(&String::from_utf8_lossy(&data));
                    }
                }
                Some(cua_spacesd_client::ProcessEvent::Exit(s)) => {
                    exit = Some(s);
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        match exit {
            Some(s) if s.success() => Ok(seen.into()),
            _ => Err(Error::Install(
                seen.iter()
                    .rev()
                    .find(|p| p.phase == "error")
                    .map(|p| format!("{}: {}", p.id, p.detail))
                    .unwrap_or_else(|| format!("install failed: {}", stderr.trim())),
            )),
        }
    }

    /// Copies the cua skills into `h`'s skills directory in the guest (the
    /// same registry and bundle `cua agents setup` uses on the host).
    pub async fn install_skills(&self, h: &Harness) -> Result<Vec<String>> {
        let Some(spec) = h.skills_agent.and_then(cua_agent_setup::registry::find) else {
            return Ok(vec![]);
        };
        let Some(loc) = spec.skills else {
            return Ok(vec![]);
        };
        let env = cua_agent_setup::HostEnv {
            home: self.home.clone().into(),
            vars: Default::default(),
            path: vec![],
            app_dirs: vec![],
            os: cua_agent_setup::Os::Linux,
            run_agent_clis: false,
            // The guest's own cua: the bundled names, whatever the host is.
            channel: cua_agent_setup::CuaChannel::Stable,
        };
        let dir = loc.resolve(&env).to_string_lossy().replace('\\', "/");
        let mut done = vec![];
        let mut writes: Vec<(String, Vec<u8>)> = vec![];
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        for skill in cua_agent_setup::skills::bundled() {
            for (rel, bytes) in cua_agent_setup::skills::files(&skill.name)? {
                hasher.update(skill.name.as_bytes());
                hasher.update(rel.as_bytes());
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
                writes.push((format!("{dir}/{}/{rel}", skill.name), bytes.to_vec()));
            }
            done.push(format!("{dir}/{}", skill.name));
        }
        // One marker names the bundle that is in place: a start finds it
        // current and writes nothing, instead of one call per file.
        let marker = format!("{dir}/.cua-skills-{}", hex::encode(&hasher.finalize()[..8]));
        if self.read(&marker, 0, 1).await?.is_some() {
            return Ok(done);
        }
        futures_util::future::try_join_all(
            writes
                .into_iter()
                .map(|(path, bytes)| async move { self.write(&path, bytes, 0o644).await }),
        )
        .await?;
        self.write(&marker, b"1".to_vec(), 0o644).await?;
        Ok(done)
    }

    /// Whether a start of `h` must run the install script: asked for, and
    /// something is missing. With every tool in place the script only prints
    /// that it found them, and each of its steps writes an event (a process
    /// or two in the guest, a quarter of a second each on a sandboxed
    /// kernel), so a start with the tools there skips it.
    async fn install_wanted(&self, h: &Harness, asked: bool) -> bool {
        asked && !self.tools_in_place(h).await
    }

    /// Whether the tools of `h` (and the runner's own) are installed under
    /// the guest user's home by this crate, in one guest call. A tool baked
    /// into the image, or one with operating system packages, always takes
    /// the script.
    async fn tools_in_place(&self, h: &Harness) -> bool {
        let mut ids: Vec<&str> = vec!["acp-sdk", "mcp-remote"];
        ids.extend(h.installs.iter().copied());
        let Ok(order) = installables::resolve(&ids) else {
            return false;
        };
        let mut tests = vec![];
        for id in &order {
            let Some(it) = installables::get(id) else {
                return false;
            };
            if !it.apt.is_empty() {
                return false;
            }
            tests.push(format!(
                "[ -f {} ]",
                quote(&format!(
                    "{}/{}/{id}/{}/.cua-installed",
                    self.home.trim_end_matches('/'),
                    installables::TOOLS_DIR,
                    it.version
                ))
            ));
        }
        let script = format!("{} && echo in-place", tests.join(" && "));
        matches!(
            self.sh(&script, Duration::from_secs(30)).await,
            Ok(out) if out.trim() == "in-place"
        )
    }

    /// Puts what every start of `h` needs in the guest, once and in
    /// parallel: the bridge pipe, the runner and the cua skills, each skipped
    /// when it is already there. Safe to run ahead of a start (when an agent
    /// is added to a Space) and again at the start.
    pub async fn prewarm(&self, h: &Harness, skills: bool) -> Result<()> {
        let (bridge, runner, skills) =
            futures_util::future::join3(self.bridge_path(), self.runner_dir(), async {
                if skills {
                    self.install_skills(h).await.map(|_| ())
                } else {
                    Ok(())
                }
            })
            .await;
        bridge?;
        runner?;
        // Skills are a nicety: a start notes the failure and goes on.
        let _ = skills;
        Ok(())
    }

    /// Uploads the bridge pipe once per version and returns its path.
    async fn bridge_path(&self) -> Result<String> {
        use sha2::Digest;
        let hash = hex::encode(&sha2::Sha256::digest(BRIDGE.as_bytes())[..6]);
        let path = format!(
            "{}/{}/cua-bridge/{hash}/bridge.mjs",
            self.home.trim_end_matches('/'),
            installables::TOOLS_DIR
        );
        if self.read(&path, 0, 1).await?.is_none() {
            self.write(&path, BRIDGE.as_bytes().to_vec(), 0o644).await?;
        }
        Ok(path)
    }

    async fn runner_dir(&self) -> Result<String> {
        use sha2::Digest;
        let hash = hex::encode(&sha2::Sha256::digest(RUNNER.as_bytes())[..6]);
        let dir = format!(
            "{}/{}/cua-runner/{hash}",
            self.home.trim_end_matches('/'),
            installables::TOOLS_DIR
        );
        if self
            .read(&format!("{dir}/runner.mjs"), 0, 1)
            .await?
            .is_none()
        {
            self.write(
                &format!("{dir}/runner.mjs"),
                RUNNER.as_bytes().to_vec(),
                0o644,
            )
            .await?;
        }
        Ok(dir)
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_script(
        home: &str,
        h: &Harness,
        rdir: &str,
        runner_dir: &str,
        install: bool,
        repo: Option<(&str, Option<&str>, &str)>,
        prelude: &[String],
    ) -> Result<String> {
        let q = quote(rdir);
        let mut ids: Vec<&str> = vec!["acp-sdk", "mcp-remote"];
        ids.extend(h.installs.iter().copied());
        let mut s = format!(
            "#!/bin/sh\n# cua agent run launcher (generated)\numask 077\ncd {q} || exit 1\n\
             export CUA_EVENTS_FILE={q}/events.jsonl\n\
             export CUA_AGENT_RUN_ID=\"$(basename {q})\"\n\
             cua_state() {{ printf '{{\"status\":\"%s\",\"error\":%s,\"turn\":0}}' \"$1\" \"$2\" > {q}/.state.tmp && mv {q}/.state.tmp {q}/state.json; }}\n\
             cua_event() {{ n=$(( $(wc -l < {q}/events.jsonl 2>/dev/null || echo 0) + 1 )); \
             printf '{{\"seq\":%s,\"ts\":%s000,\"turn\":0,\"type\":\"%s\",\"message\":\"%s\"}}\\n' \"$n\" \"$(date +%s)\" \"$1\" \"$2\" >> {q}/events.jsonl; }}\n\
             [ -f {q}/state.json ] || cua_state installing null\n"
        );
        if install {
            s.push_str(&format!(
                "(\n{}\n) >> {q}/install.log 2>&1 || {{ cua_state failed '\"install failed; see install.log\"'; cua_event error 'install failed; see install.log'; exit 1; }}\n",
                installables::script(&ids)?
            ));
        } else {
            s.push_str("export PATH=\"$HOME/.cua/bin:$PATH\"\n");
        }
        if let Some((url, branch, cwd)) = repo {
            let branch = branch
                .map(|b| format!("--branch {} ", quote(b)))
                .unwrap_or_default();
            s.push_str(&format!(
                "if [ ! -e {cwd}/.git ]; then\n\
                 cua_event notice {msg}\n\
                 GIT_TERMINAL_PROMPT=0 git clone --quiet --depth 50 {branch}-- {url} {cwd} >> {q}/install.log 2>&1 \
                 || {{ cua_state failed '\"git clone failed; see install.log\"'; cua_event error 'git clone failed'; exit 1; }}\n\
                 fi\n",
                cwd = quote(cwd),
                url = quote(url),
                msg = quote(&json_inner(&format!("cloning {}", without_credentials(url)))),
            ));
        }
        for line in prelude {
            s.push_str(line);
            s.push('\n');
        }
        let acp_sdk = installables::install_dir(home, "acp-sdk").expect("in manifest");
        s.push_str(&format!(
            "ln -sfn {} {}/node_modules\n\
             exec \"$HOME/.cua/bin/node\" {}/runner.mjs {q}\n",
            quote(&format!("{acp_sdk}/node_modules")),
            quote(runner_dir),
            quote(runner_dir),
        ));
        Ok(s)
    }

    async fn spawn_run(&self, run_id: &str) -> Result<String> {
        let tag = format!("{TAG_PREFIX}{run_id}");
        let rdir = self.run_dir(run_id);
        let handle = self
            .guest
            .spawn(
                Command::new("/bin/sh")
                    .arg(format!("{rdir}/launch.sh"))
                    .cwd(rdir)
                    .tag(tag.clone()),
            )
            .await?;
        handle.detach();
        Ok(tag)
    }

    /// Starts `harness` on `prompt` and returns at once: the run continues
    /// in the sandbox (fire and forget), readable through
    /// [`Agents::events`], [`Agents::status`] and [`Agents::result`].
    pub async fn start(&self, harness: &str, prompt: &str, opts: RunOptions) -> Result<Started> {
        let h = harness::harness(harness).ok_or_else(|| {
            Error::Invalid(format!(
                "unknown harness {harness:?}; known: {}",
                harness::ids().join(", ")
            ))
        })?;
        if !h.ready {
            return Err(Error::Unsupported(format!(
                "{} is not supported yet (ready: {})",
                h.name,
                harness::ready().join(", ")
            )));
        }
        for k in opts.env.keys() {
            valid_env_name(k)?;
        }
        let run_id = format!("run-{:08x}", rand::random::<u32>());
        let rdir = self.run_dir(&run_id);
        if let Some(name) = &opts.home
            && !valid_home_name(name)
        {
            return Err(Error::Invalid(format!(
                "agent name {name:?}: use 1-63 of a-z, 0-9, `.`, `_`, `-`"
            )));
        }
        if opts.home_dir.is_some() && opts.home.is_none() {
            return Err(Error::Invalid(
                "home_dir needs home (the agent's name)".into(),
            ));
        }
        if let Some(d) = &opts.home_dir
            && !d.starts_with('/')
        {
            return Err(Error::Invalid(format!("home_dir {d:?} must be absolute")));
        }
        let home_dir = opts.home.as_deref().map(|n| {
            opts.home_dir
                .clone()
                .unwrap_or_else(|| self.agent_home_dir(n))
        });
        let cwd = opts.cwd.clone().unwrap_or_else(|| match &home_dir {
            Some(h) => format!("{h}/work"),
            None => format!("{rdir}/work"),
        });
        let started = self
            .start_in(h, prompt, opts, run_id.clone(), home_dir, cwd)
            .await;
        // Nobody learns the id of a run that did not start: do not leave its
        // directory, with the credentials in it, behind. One whose process is
        // there after all (its answer was lost) keeps it.
        if started.is_err() && self.alive(&run_id).await == Some(false) {
            let _ = self.guest.remove(&rdir, true).await;
        }
        started
    }

    /// [`Agents::start`] once its options are checked: makes the run's
    /// directory, writes its files and starts it.
    async fn start_in(
        &self,
        h: &Harness,
        prompt: &str,
        opts: RunOptions,
        run_id: String,
        home_dir: Option<String>,
        cwd: String,
    ) -> Result<Started> {
        let rdir = self.run_dir(&run_id);
        let mut notes = vec![];
        // The run directory is private to the guest user. With a repo, the
        // clone creates the working directory.
        let mk_cwd = if opts.repo.is_some() {
            String::new()
        } else {
            quote(&cwd)
        };
        let mk_home = home_dir.as_deref().map(quote).unwrap_or_default();
        // These guest calls do not depend on each other, so they run
        // together (they used to run one after the other): the credential
        // probe (a run without a credential fails with "Authentication
        // required" only after the install; refuse it before anything is
        // installed), the run directory, and the files every start shares
        // (bridge, runner, skills: each skipped when already in place).
        let probe = async {
            if needs_probe(h, &opts) {
                // A probe that cannot run decides nothing.
                self.sh(&h.auth_probe(), Duration::from_secs(30)).await.ok()
            } else {
                None
            }
        };
        let mkdir_script = format!(
            "umask 077; mkdir -p {mk_cwd} {mk_home} {r}/inbox/done {r}/attachments {r}/{BRIDGE_DIR}",
            r = quote(&rdir)
        );
        let mkdirs = self.sh(&mkdir_script, Duration::from_secs(30));
        let shared = async {
            let (bridge, runner, skills) = futures_util::future::join3(
                async {
                    if opts.bridge {
                        self.bridge_path().await.map(Some)
                    } else {
                        Ok(None)
                    }
                },
                self.runner_dir(),
                async {
                    if opts.skills.unwrap_or(true) {
                        Some(self.install_skills(h).await)
                    } else {
                        None
                    }
                },
            )
            .await;
            Ok::<_, Error>((bridge?, runner?, skills))
        };
        let (probe, mkdirs, shared) = futures_util::future::join3(probe, mkdirs, shared).await;
        if needs_probe(h, &opts)
            && let Some(note) = credential_check(h, probe.as_deref())?
        {
            notes.push(note);
        }
        mkdirs.map_err(|e| folders_failed(home_dir.as_deref().unwrap_or(&cwd), e))?;
        let (bridge_file, runner_dir, skills_done) = shared?;
        if let Some(Err(e)) = skills_done {
            notes.push(format!("cua skills were not installed: {e}"));
        }
        let endpoint = opts.endpoint.clone().map(|mut e| {
            if e.model.is_none() {
                e.model = opts.model.clone();
            }
            e
        });
        let mut launch = harness::launch_with_config(
            h,
            endpoint.as_ref(),
            opts.model.as_deref(),
            &rdir,
            &cwd,
            home_dir.as_deref(),
            opts.hermes_config.as_deref(),
        )?;
        harness::apply_effort(h, &mut launch, opts.effort.as_deref());
        if opts.durable.as_ref().is_some_and(|d| d.guard) {
            launch.env.extend(crate::durable::guard_env(h));
        }
        let hermes_config_path = if h.id == "hermes" {
            home_dir
                .as_deref()
                .map(|d| format!("{d}/hermes/config.yaml"))
        } else {
            None
        };
        futures_util::future::try_join_all(launch.files.iter().map(|f| {
            let path = if f.rel.starts_with('/') {
                f.rel.clone()
            } else {
                format!("{rdir}/{}", f.rel)
            };
            let preserve_hermes_config = hermes_config_path.as_deref() == Some(path.as_str());
            async move {
                let body = if preserve_hermes_config {
                    let limit = harness::MAX_HERMES_CONFIG_BYTES;
                    let existing = self
                        .read(&path, 0, (limit + 1) as u64)
                        .await?
                        .unwrap_or_default();
                    if existing.len() > limit {
                        return Err(Error::Invalid(format!(
                            "cannot update Hermes config {path}: file exceeds {limit} bytes"
                        )));
                    }
                    harness::merge_hermes_config(&path, &existing, &f.body)?
                } else {
                    f.body.clone()
                };
                self.write(&path, body, 0o600).await
            }
        }))
        .await?;
        // Secrets: the caller's env, plus MCP header values.
        let mut secrets: BTreeMap<String, String> = opts.env.clone();
        // A ChatGPT sign-in copied from the person's Mac becomes the guest's
        // own `~/.codex/auth.json` (0600) when it has none; it never reaches
        // the agent's environment.
        if let Some(auth) = secrets.remove(CODEX_AUTH_ENV)
            && h.id == "openai-codex"
            && !auth.trim().is_empty()
        {
            let file = format!("{}/.codex/auth.json", self.home.trim_end_matches('/'));
            let existing = self.read_record(&file).await?.unwrap_or_default();
            if codex_auth_replaces(&auth, &existing) {
                self.write(&file, auth.into_bytes(), 0o600).await?;
            }
        }
        let mut mcp: Vec<Value> = vec![];
        let mut servers = opts.mcp_servers.clone();
        if opts.sandbox_mcp.unwrap_or(h.sandbox_mcp)
            && let Some(g) = &self.spacesd_mcp
        {
            servers.insert(0, g.server_for(&run_id));
        }
        if let Some(bridge) = bridge_file {
            servers.push(McpServer {
                name: BRIDGE_SERVER.into(),
                command: Some(format!("{}/.cua/bin/node", self.home.trim_end_matches('/'))),
                args: vec![bridge, format!("{rdir}/{BRIDGE_DIR}")],
                ..Default::default()
            });
        }
        for (i, s) in servers.iter().enumerate() {
            if let Some(url) = &s.url {
                let headers: Vec<Value> = s
                    .headers
                    .iter()
                    .enumerate()
                    .map(|(j, (k, v))| {
                        let name = format!("CUA_MCP_{i}_{j}");
                        secrets.insert(name.clone(), v.clone());
                        json!({"name": k, "value": format!("${{{name}}}")})
                    })
                    .collect();
                mcp.push(json!({"type": "http", "name": s.name, "url": url, "headers": headers}));
            } else if let Some(cmd) = &s.command {
                let env: Vec<Value> = s
                    .env
                    .iter()
                    .enumerate()
                    .map(|(j, (k, v))| {
                        let name = format!("CUA_MCP_{i}_E{j}");
                        secrets.insert(name.clone(), v.clone());
                        json!({"name": k, "value": format!("${{{name}}}")})
                    })
                    .collect();
                mcp.push(json!({"name": s.name, "command": cmd, "args": s.args, "env": env}));
            } else {
                return Err(Error::Invalid(format!(
                    "MCP server {:?} needs a url or a command",
                    s.name
                )));
            }
        }
        // Attachments.
        let files = self.attach(&rdir, &opts.files, true).await?;
        // The run's files are uploaded together, once they are all known.
        let mut uploads: Vec<(String, Vec<u8>, u32)> = vec![];
        let (command, args) = match &launch.wrapper {
            Some(w) => {
                uploads.push((format!("{rdir}/agent.sh"), w.clone().into(), 0o700));
                ("/bin/sh".to_string(), vec![format!("{rdir}/agent.sh")])
            }
            None => {
                let mut args: Vec<String> = h.acp[1..].iter().map(|s| s.to_string()).collect();
                args.extend(launch.args.iter().cloned());
                (format!("{}/.cua/bin/{}", self.home, h.acp[0]), args)
            }
        };
        let mut env: BTreeMap<String, String> = launch.env.iter().cloned().collect();
        env.insert(
            "PATH".into(),
            format!(
                "{}/.cua/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                self.home
            ),
        );
        let run = json!({
            "harness": h.id,
            "agent": {"command": command, "args": args},
            "cwd": cwd,
            "env": env,
            "prompt": prompt,
            "files": files,
            "mcpServers": mcp,
            "exitWhenIdle": opts.exit_when_idle || opts.durable.is_some(),
            "idleExitSecs": opts.idle_exit_secs.unwrap_or(DEFAULT_IDLE_EXIT_SECS),
            "authMethod": h.auth_method,
            "authHint": h.auth_hint(),
            "keyCheck": harness::key_check(h, &opts.env, endpoint.as_ref()),
            "mcpBridge": format!("{}/.cua/bin/mcp-remote", self.home),
            "modeKinds": h.mode_kinds,
            "guardModeKinds": crate::durable::guard_mode_kinds(h),
            "secretEnv": opts.durable.as_ref().map(|_| opts.env.keys().collect::<Vec<_>>()),
            "durable": opts.durable.as_ref().map(|d| d.run_section(Some(&rdir))),
            "resume": resume_section(&opts)?,
        });
        uploads.push((
            format!("{rdir}/run.json"),
            serde_json::to_vec_pretty(&run)?,
            0o600,
        ));
        uploads.push((
            format!("{rdir}/secrets.json"),
            serde_json::to_vec(&secrets)?,
            0o600,
        ));
        let meta = RunMeta {
            run_id: run_id.clone(),
            harness: h.id.into(),
            prompt: prompt.into(),
            cwd: cwd.clone(),
            created_at: now(),
            label: opts.label.clone(),
            repo: opts.repo.as_deref().map(without_credentials),
            home: opts.home.clone(),
            cred_hash: Some(credential_hash(h.id, &opts.env)),
        };
        uploads.push((
            format!("{rdir}/meta.json"),
            serde_json::to_vec(&meta)?,
            0o600,
        ));
        if let Some(d) = &opts.durable {
            // A journal restored from the Cua Volume goes in before the
            // runner starts (its fence and plan read it at start).
            let state_dir = d.state_dir.clone().unwrap_or_else(|| rdir.clone());
            for (name, body) in &d.restore {
                if !crate::durable::JOURNAL_FILES.contains(&name.as_str()) {
                    return Err(Error::Invalid(format!(
                        "{name} is not a journal file ({})",
                        crate::durable::JOURNAL_FILES.join(", ")
                    )));
                }
                uploads.push((format!("{state_dir}/{name}"), body.clone(), 0o600));
            }
        }
        let script = Self::launch_script(
            &self.home,
            h,
            &rdir,
            &runner_dir,
            self.install_wanted(h, opts.install.unwrap_or(true)).await,
            opts.repo
                .as_deref()
                .map(|r| (r, opts.branch.as_deref(), cwd.as_str())),
            &launch.prelude,
        )?;
        uploads.push((format!("{rdir}/launch.sh"), script.into(), 0o700));
        futures_util::future::try_join_all(
            uploads
                .into_iter()
                .map(|(path, bytes, mode)| async move { self.write(&path, bytes, mode).await }),
        )
        .await?;
        let tag = self.spawn_run(&run_id).await?;
        Ok(Started {
            run_id,
            harness: h.id.into(),
            process_tag: tag,
            cwd,
            run_dir: rdir,
            notes,
        })
    }

    /// Starts a durable run again at a higher `epoch`: the same run
    /// directory and journal, a new runner. The new runner raises the epoch
    /// fence first, so a runner that is still alive somewhere is cut off; it
    /// resumes the agent's session and sends it a recovery note. The caller
    /// (a re-driver) owns the epoch counter; the run's secrets are still in
    /// the run directory.
    pub async fn redrive(&self, run_id: &str, epoch: u64) -> Result<Started> {
        valid_run_id(run_id)?;
        let rdir = self.run_dir(run_id);
        let raw = self
            .read_record(&format!("{rdir}/run.json"))
            .await?
            .ok_or_else(|| Error::NotFound(format!("run {run_id}")))?;
        let next = crate::durable::redrive_run_json(&raw, epoch)?;
        self.write(&format!("{rdir}/run.json"), next, 0o600).await?;
        let meta: RunMeta = self
            .json_file(&format!("{rdir}/meta.json"))
            .await?
            .and_then(|v| serde_json::from_value(v).ok())
            .ok_or_else(|| Error::NotFound(format!("run {run_id} metadata")))?;
        let tag = self.spawn_run(run_id).await?;
        Ok(Started {
            run_id: run_id.into(),
            harness: meta.harness,
            process_tag: tag,
            cwd: meta.cwd,
            run_dir: rdir,
            notes: vec![],
        })
    }

    /// Whether the run's process lives; `None` when the computer did not say.
    async fn alive(&self, run_id: &str) -> Option<bool> {
        self.has_process(run_id).await.ok()
    }

    async fn has_process(&self, run_id: &str) -> Result<bool> {
        let tag = format!("{TAG_PREFIX}{run_id}");
        let procs = self.guest.list_processes(false).await?;
        Ok(procs.iter().any(|p| p.tag == tag))
    }

    async fn json_file(&self, path: &str) -> Result<Option<Value>> {
        Ok(self
            .read_record(path)
            .await?
            .and_then(|b| serde_json::from_slice(&b).ok()))
    }

    /// What a status is made of: the run's metadata, its state, and whether
    /// its process lives. The three guest reads go out together, so it costs
    /// one round trip.
    async fn read_run(&self, run_id: &str) -> Result<(RunMeta, Value, Result<bool>)> {
        let rdir = self.run_dir(run_id);
        let (meta_path, state_path) = (format!("{rdir}/meta.json"), format!("{rdir}/state.json"));
        let (meta, state, alive) = tokio::join!(
            self.json_file(&meta_path),
            self.json_file(&state_path),
            self.has_process(run_id)
        );
        let (meta, state) = (meta?, state?);
        let Some(meta) = meta.and_then(|v| serde_json::from_value::<RunMeta>(v).ok()) else {
            return Err(Error::NotFound(format!("no run {run_id} in this sandbox")));
        };
        Ok((meta, state.unwrap_or(Value::Null), alive))
    }

    /// One run's status. Never disturbs the run.
    pub async fn status(&self, run_id: &str) -> Result<RunInfo> {
        valid_run_id(run_id)?;
        match self.read_run(run_id).await {
            Ok((meta, state, alive)) => Ok(info(run_id, meta, &state, alive.ok())),
            Err(e @ Error::NotFound(_)) => Err(e),
            Err(e) => Ok(RunInfo {
                run_id: run_id.into(),
                harness: None,
                status: RunStatus::Unknown,
                phase: "unknown".into(),
                reason: format!("could not read the run: {e}"),
                turn: 0,
                session_id: None,
                stop_reason: None,
                error: None,
                alive: None,
                accepts_message: false,
                meta: None,
            }),
        }
    }

    /// Every run in the sandbox, newest first.
    pub async fn list(&self) -> Result<Vec<RunInfo>> {
        match read_runs(&self.guest).await? {
            Some(runs) => Ok(runs),
            None => self.list_by_shell().await,
        }
    }

    /// [`Agents::list`] over `guest` without opening an [`Agents`], which
    /// runs commands on the computer. Use it for a list an app refreshes on
    /// its own: a command there counts as someone connected.
    pub async fn list_on(guest: &SpacesdClient) -> Result<Vec<RunInfo>> {
        match read_runs(guest).await? {
            Some(runs) => Ok(runs),
            None => Agents::new(guest.clone()).await?.list_by_shell().await,
        }
    }

    /// The list on a cua-spacesd without `AgentRunsService`.
    async fn list_by_shell(&self) -> Result<Vec<RunInfo>> {
        let root = format!("{}/{RUNS_DIR}", self.home.trim_end_matches('/'));
        let out = self
            .sh(
                &format!(
                    "for d in {q}/run-*/; do [ -f \"$d/meta.json\" ] || continue; \
                     cat \"$d/meta.json\"; printf %s {rs}; cat \"$d/state.json\" 2>/dev/null; printf %s {rs}; done; true",
                    q = quote(&root),
                    rs = quote(RS)
                ),
                Duration::from_secs(60),
            )
            .await?;
        let procs = self.guest.list_processes(false).await.ok();
        let parts: Vec<&str> = out.split(RS).collect();
        let mut runs = vec![];
        for pair in parts.chunks(2) {
            let [m, s] = pair else { continue };
            let Ok(meta) = serde_json::from_str::<RunMeta>(m.trim()) else {
                continue;
            };
            let state: Value = serde_json::from_str(s.trim()).unwrap_or(Value::Null);
            let alive = procs.as_ref().map(|p| {
                let tag = format!("{TAG_PREFIX}{}", meta.run_id);
                p.iter().any(|x| x.tag == tag)
            });
            runs.push(info(&meta.run_id.clone(), meta, &state, alive));
        }
        newest_first(&mut runs);
        Ok(runs)
    }

    /// Events from byte `cursor` (0 = the start), at most `max`.
    pub async fn events(&self, run_id: &str, cursor: u64, max: usize) -> Result<EventPage> {
        valid_run_id(run_id)?;
        let path = format!("{}/events.jsonl", self.run_dir(run_id));
        // A line (an event with an image in it) can be bigger than a page: the
        // window grows until it holds one, so the reader never stops at it.
        events::read_page(
            |offset, length| self.read(&path, offset, length),
            cursor,
            max.max(1),
            PAGE_BYTES,
        )
        .await
    }

    /// The newest events: all of them, or those whole in the last
    /// [`ALL_EVENTS_BYTES`] of a longer log.
    async fn all_events(&self, run_id: &str) -> Result<Vec<AgentEvent>> {
        let path = format!("{}/events.jsonl", self.run_dir(run_id));
        let len = match self.guest.stat(&path).await {
            Ok(e) => e.size,
            Err(cua_spacesd_client::Error::PathNotFound(_)) => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        // From the byte before: when it ends a line, the next one is whole.
        let from = len.saturating_sub(ALL_EVENTS_BYTES + 1);
        let bytes = self
            .read(&path, from, ALL_EVENTS_BYTES + 1)
            .await?
            .unwrap_or_default();
        let whole = match bytes.iter().position(|b| *b == b'\n') {
            Some(nl) if from > 0 => &bytes[nl + 1..],
            _ => &bytes[..],
        };
        Ok(events::page(whole, 0, usize::MAX).events)
    }

    /// Puts `msg` in the run's inbox and returns its path there.
    async fn post(&self, run_id: &str, msg: Value) -> Result<String> {
        let path = format!(
            "{}/inbox/{:013}-{:04x}.json",
            self.run_dir(run_id),
            (now() * 1000.0) as u64,
            rand::random::<u16>()
        );
        self.write(&path, serde_json::to_vec(&msg)?, 0o600).await?;
        Ok(path)
    }

    /// Whether `message` waits in the inbox with no runner to read it. A
    /// runner that has recorded its end reads no more, though its process
    /// lives on for some seconds while it stops the agent: this waits for it
    /// to go. `before` is what stands when the computer does not answer.
    async fn left_unread(&self, run_id: &str, message: &str, before: &RunInfo) -> bool {
        let state_path = format!("{}/state.json", self.run_dir(run_id));
        let deadline = tokio::time::Instant::now() + RUNNER_EXIT_WAIT;
        loop {
            let (state, alive) = tokio::join!(self.json_file(&state_path), self.alive(run_id));
            if alive.or(before.alive) == Some(false) {
                break;
            }
            let ended = state.ok().flatten().is_some_and(|s| {
                matches!(
                    s.get("status").and_then(Value::as_str),
                    Some("exited" | "failed")
                )
            });
            if !ended {
                return false;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        !matches!(self.read(message, 0, 1).await, Ok(None))
    }

    /// Uploads a message's files into the run and returns their paths. The
    /// first message's go right into `attachments/`; a name already used
    /// there, and any later message's, gets a folder of its own, so a file
    /// an earlier prompt points to is never replaced.
    async fn attach(&self, rdir: &str, files: &[Attachment], first: bool) -> Result<Vec<String>> {
        let mut paths: Vec<String> = vec![];
        for a in files {
            let name = std::path::Path::new(&a.name)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .ok_or_else(|| Error::Invalid(format!("bad attachment name {:?}", a.name)))?;
            let mut path = format!("{rdir}/attachments/{name}");
            if !first || paths.contains(&path) {
                let own = rand::random::<u64>();
                path = format!("{rdir}/attachments/{own:016x}/{name}");
            }
            self.write(&path, a.bytes.clone(), 0o600).await?;
            paths.push(path);
        }
        Ok(paths)
    }

    /// Sends a follow-up. A running turn finishes first (the prompt is
    /// queued); a runner that exited is restarted and resumes the session.
    pub async fn send(&self, run_id: &str, text: &str, files: Vec<Attachment>) -> Result<RunInfo> {
        self.send_with_model(run_id, text, files, None).await
    }

    /// [`Self::send`] with the model the turn should use: an open session
    /// switches to it before the turn when the agent offers it (no restart).
    pub async fn send_with_model(
        &self,
        run_id: &str,
        text: &str,
        files: Vec<Attachment>,
        model: Option<&str>,
    ) -> Result<RunInfo> {
        let before = self.status(run_id).await?;
        let message = self.deliver(run_id, text, files, &before, model).await?;
        let sent = self.status(run_id).await?;
        // A runner that installs or starts reads its inbox before it says it
        // is idle.
        if matches!(sent.phase.as_str(), "waiting" | "working") {
            self.taken(&message).await;
        }
        Ok(sent)
    }

    /// Waits until the runner has read `message`. Until then the run's state
    /// is that of the turn before, and [`Agents::wait`] would return its
    /// result as the answer.
    async fn taken(&self, message: &str) {
        let deadline = tokio::time::Instant::now() + MESSAGE_TAKEN_WAIT;
        while !matches!(self.read(message, 0, 1).await, Ok(None))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// [`Self::send_with_model`] for a caller that read the run's status
    /// just now (`before`). After the write it looks once whether the runner
    /// is still there to read the message, and restarts the run when it is
    /// not. The events say what the turn it starts did.
    pub async fn send_after(
        &self,
        run_id: &str,
        text: &str,
        files: Vec<Attachment>,
        before: &RunInfo,
        model: Option<&str>,
    ) -> Result<()> {
        self.deliver(run_id, text, files, before, model).await?;
        Ok(())
    }

    /// [`Self::send_after`], with the path of the message in the inbox.
    async fn deliver(
        &self,
        run_id: &str,
        text: &str,
        files: Vec<Attachment>,
        before: &RunInfo,
        model: Option<&str>,
    ) -> Result<String> {
        if matches!(before.status, RunStatus::Unknown) {
            return Err(Error::Guest(before.reason.clone()));
        }
        let rdir = self.run_dir(run_id);
        let paths = self.attach(&rdir, &files, false).await?;
        let message = self
            .post(
                run_id,
                match model {
                    Some(m) => json!({"op": "prompt", "text": text, "files": paths, "model": m}),
                    None => json!({"op": "prompt", "text": text, "files": paths}),
                },
            )
            .await?;
        if self.left_unread(run_id, &message, before).await {
            // Restart: installs are cached, the runner resumes the session.
            // `starting` tells another sender that this runner is a new one.
            // The file is the computer's: it may not hold an object.
            let state = self.json_file(&format!("{rdir}/state.json")).await?;
            if let Some(mut state) = state.filter(Value::is_object) {
                state["status"] = json!("starting");
                state["error"] = Value::Null;
                self.write(
                    &format!("{rdir}/state.json"),
                    serde_json::to_vec(&state)?,
                    0o600,
                )
                .await?;
            }
            // Another message may have restarted the run just before: that
            // runner reads this one from the inbox too.
            if let Err(e) = self.spawn_run(run_id).await
                && self.alive(run_id).await != Some(true)
            {
                return Err(e);
            }
        }
        Ok(message)
    }

    /// Interrupts the turn in flight (ACP `session/cancel`); the session
    /// stays open for a follow-up.
    pub async fn interrupt(&self, run_id: &str) -> Result<RunInfo> {
        let s = self.status(run_id).await?;
        if s.alive == Some(true) {
            self.post(run_id, json!({"op": "cancel"})).await?;
        }
        Ok(s)
    }

    /// Stops the run and verifies its process is gone.
    pub async fn stop(&self, run_id: &str) -> Result<RunInfo> {
        let s = self.status(run_id).await?;
        // A terminal following the run (`show`), if any.
        let _ = self
            .guest
            .process()
            .signal_process(pb::SignalProcessRequest {
                process: Some(pb::ProcessSelector {
                    selector: Some(pb::process_selector::Selector::Tag(format!(
                        "{TAG_PREFIX}{run_id}/view"
                    ))),
                }),
                signal: pb::Signal::Term as i32,
                process_group: true,
            })
            .await;
        // A run whose files cannot be read can still be stopped.
        if s.alive == Some(true) || (s.alive.is_none() && self.alive(run_id).await == Some(true)) {
            let stop = self.post(run_id, json!({"op": "stop"})).await?;
            for _ in 0..30 {
                if self.alive(run_id).await == Some(false) {
                    return self.status(run_id).await;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            for sig in [pb::Signal::Term, pb::Signal::Kill] {
                let _ = self
                    .guest
                    .process()
                    .signal_process(pb::SignalProcessRequest {
                        process: Some(pb::ProcessSelector {
                            selector: Some(pb::process_selector::Selector::Tag(format!(
                                "{TAG_PREFIX}{run_id}"
                            ))),
                        }),
                        signal: sig as i32,
                        process_group: true,
                    })
                    .await;
                tokio::time::sleep(Duration::from_secs(2)).await;
                if self.alive(run_id).await == Some(false) {
                    // A run ended before its runner read the inbox (still
                    // installing) leaves the request there, and it would stop
                    // the next start before that reads its message.
                    match self.guest.remove(&stop, false).await {
                        Ok(_) | Err(cua_spacesd_client::Error::PathNotFound(_)) => {}
                        Err(e) => return Err(e.into()),
                    }
                    break;
                }
            }
        }
        self.status(run_id).await
    }

    /// The last turn's outcome, from the event log.
    pub async fn result(&self, run_id: &str) -> Result<RunResult> {
        let s = self.status(run_id).await?;
        let evs = self.all_events(run_id).await?;
        Ok(summarize(run_id, s.status, &evs))
    }

    /// The result once no turn is running, else the phase the run is in.
    /// Fails when the computer could not say: that is not an end.
    async fn ended(&self, run_id: &str) -> Result<std::result::Result<RunResult, String>> {
        let (meta, state, alive) = self.read_run(run_id).await?;
        let s = info(run_id, meta, &state, Some(alive?));
        if s.status == RunStatus::Running {
            return Ok(Err(s.phase));
        }
        let evs = self.all_events(run_id).await?;
        Ok(Ok(summarize(run_id, s.status, &evs)))
    }

    /// Waits until no turn is running (or `timeout`), then returns the
    /// result. A computer that stops answering for a while (a lost
    /// connection) does not end the wait; one that stays away does, with its
    /// error.
    pub async fn wait(&self, run_id: &str, timeout: Duration) -> Result<RunResult> {
        valid_run_id(run_id)?;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut answered = tokio::time::Instant::now();
        loop {
            let phase = match self.ended(run_id).await {
                Ok(Ok(result)) => return Ok(result),
                Ok(Err(phase)) => {
                    answered = tokio::time::Instant::now();
                    phase
                }
                Err(Error::Client(e))
                    if (e.is_retryable() || matches!(e, cua_spacesd_client::Error::Timeout(_)))
                        && answered.elapsed() < WAIT_UNREACHABLE =>
                {
                    format!("not answering ({e})")
                }
                Err(e) => return Err(e),
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Timeout(format!(
                    "{run_id} is still {phase} after {timeout:?}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
        }
    }

    /// Files in the run's working directory changed since it started.
    pub async fn artifacts(&self, run_id: &str) -> Result<Vec<Artifact>> {
        let s = self.status(run_id).await?;
        let meta = s
            .meta
            .ok_or_else(|| Error::NotFound(format!("no run {run_id}")))?;
        let out = self
            .sh(
                // Only GNU find has `-printf`; a macOS Space has BSD find and
                // stat.
                &format!(
                    "if find / -maxdepth 0 -printf '' >/dev/null 2>&1; then \
                     set -- -printf '%s\\t%T@\\t%p\\n'; \
                     else set -- -exec stat -f '%z%t%Fm%t%N' '{{}}' +; fi; \
                     find {cwd} -type f -newer {rdir}/meta.json -not -path '*/.git/*' -not -path '*/node_modules/*' \
                     \"$@\" 2>/dev/null | head -n 2000; true",
                    cwd = quote(&meta.cwd),
                    rdir = quote(&self.run_dir(run_id)),
                ),
                Duration::from_secs(60),
            )
            .await?;
        Ok(out
            .lines()
            .filter_map(|l| {
                let mut p = l.splitn(3, '\t');
                let size = p.next()?.parse().ok()?;
                let t: f64 = p.next()?.parse().ok()?;
                Some(Artifact {
                    size,
                    modified_ms: (t * 1000.0) as u64,
                    path: p.next()?.to_string(),
                })
            })
            .collect())
    }

    /// Stops the run and deletes its directory (secrets included). A run
    /// that is not known to have stopped keeps it: without its directory
    /// nothing could find or stop the agent any more.
    pub async fn remove(&self, run_id: &str) -> Result<()> {
        let s = self.status(run_id).await?;
        if s.alive != Some(false) {
            self.stop(run_id).await?;
        }
        if s.alive != Some(false) && self.alive(run_id).await != Some(false) {
            return Err(Error::Guest(format!(
                "{run_id} did not stop, so it was not removed; try again"
            )));
        }
        self.guest.remove(&self.run_dir(run_id), true).await?;
        Ok(())
    }
}

fn newest_first(runs: &mut [RunInfo]) {
    let t = |r: &RunInfo| r.meta.as_ref().map(|m| m.created_at).unwrap_or(0.0);
    runs.sort_by(|a, b| t(b).total_cmp(&t(a)));
}

/// Every run, newest first, from `AgentRunsService`: a read that starts
/// nothing on the computer. `None` when its cua-spacesd does not serve it.
async fn read_runs(guest: &SpacesdClient) -> Result<Option<Vec<RunInfo>>> {
    let Some(records) = guest.agent_run_records().await? else {
        return Ok(None);
    };
    let mut runs: Vec<RunInfo> = records
        .into_iter()
        .filter_map(|r| {
            let meta = serde_json::from_slice::<RunMeta>(&r.meta_json).ok()?;
            let state = serde_json::from_slice(&r.state_json).unwrap_or(Value::Null);
            Some(info(&r.run_id, meta, &state, Some(r.alive)))
        })
        .collect();
    newest_first(&mut runs);
    Ok(Some(runs))
}

fn info(run_id: &str, meta: RunMeta, state: &Value, alive: Option<bool>) -> RunInfo {
    let (status, phase, reason) = classify(state, alive);
    RunInfo {
        run_id: run_id.into(),
        harness: Some(meta.harness.clone()),
        status,
        phase,
        reason,
        turn: state.get("turn").and_then(Value::as_u64).unwrap_or(0) as u32,
        session_id: state
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string),
        stop_reason: state
            .get("stopReason")
            .and_then(Value::as_str)
            .map(str::to_string),
        error: state
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string),
        alive,
        accepts_message: accepts_message(status),
        meta: Some(meta),
    }
}

/// The last turn's outcome from its events.
pub fn summarize(run_id: &str, status: RunStatus, evs: &[AgentEvent]) -> RunResult {
    let turn = evs.iter().map(|e| e.turn).max().unwrap_or(0);
    let last: Vec<&AgentEvent> = evs.iter().filter(|e| e.turn == turn).collect();
    let text = last
        .iter()
        // What a subagent said is its own, not the agent's answer.
        .filter(|e| e.kind == "message" && e.parent_tool_id.is_none())
        .filter_map(|e| e.text.as_deref())
        .collect::<Vec<_>>()
        .join("");
    let ended = last.iter().rev().find(|e| e.kind == "turn_ended");
    RunResult {
        run_id: run_id.into(),
        status,
        turn,
        text,
        stop_reason: ended.and_then(|e| e.stop_reason.clone()),
        usage: ended
            .and_then(|e| e.raw.get("usage").cloned())
            .filter(|u| !u.is_null()),
        error: last
            .iter()
            .rev()
            .find(|e| e.kind == "error")
            .and_then(|e| e.text.clone()),
        tool_calls: last.iter().filter(|e| e.kind == "tool_call").count() as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_forwarded_codex_sign_in_replaces_the_guests() {
        let new = r#"{"last_refresh":"2026-10-27T10:00:00.5Z","tokens":{}}"#;
        let old = r#"{"last_refresh":"2026-10-26T10:00:00Z","tokens":{}}"#;
        assert!(codex_auth_replaces(new, b""));
        assert!(codex_auth_replaces(new, old.as_bytes()));
        assert!(!codex_auth_replaces(old, new.as_bytes()));
        assert!(!codex_auth_replaces(old, old.as_bytes()));
        assert!(codex_auth_replaces(new, b"not json"));
        assert!(!codex_auth_replaces(r#"{"tokens":{}}"#, old.as_bytes()));
    }

    #[test]
    fn the_credential_hash_changes_with_the_credentials_only() {
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let a = credential_hash("claude-code", &env(&[("CLAUDE_CODE_OAUTH_TOKEN", "one")]));
        assert_eq!(
            a,
            credential_hash("claude-code", &env(&[("CLAUDE_CODE_OAUTH_TOKEN", "one")]))
        );
        assert_ne!(
            a,
            credential_hash("claude-code", &env(&[("CLAUDE_CODE_OAUTH_TOKEN", "two")]))
        );
        // A variable the harness does not read does not count.
        assert_eq!(
            a,
            credential_hash(
                "claude-code",
                &env(&[("CLAUDE_CODE_OAUTH_TOKEN", "one"), ("HOME_X", "y")])
            )
        );
        assert!(!a.contains("one"));
    }

    #[test]
    fn a_resume_names_the_agents_own_session() {
        let opts = |id: &str, ctx: Option<&str>| RunOptions {
            resume_session: Some(id.into()),
            resume_context: ctx.map(String::from),
            ..Default::default()
        };
        assert_eq!(resume_section(&RunOptions::default()).unwrap(), Value::Null);
        assert_eq!(
            resume_section(&opts("0b1e5c2a-1111", Some("earlier"))).unwrap(),
            json!({"sessionId": "0b1e5c2a-1111", "context": "earlier"})
        );
        assert_eq!(
            resume_section(&opts("abc", Some("  "))).unwrap()["context"],
            Value::Null
        );
        assert!(resume_section(&opts("../x", None)).is_err());
        let big = "x".repeat(RESUME_CONTEXT_MAX + 1);
        assert!(resume_section(&opts("abc", Some(&big))).is_err());
        let durable = RunOptions {
            durable: Some(Default::default()),
            ..opts("abc", None)
        };
        assert!(resume_section(&durable).is_err());
    }

    fn probe(h: &Harness, home: &std::path::Path, env: &[(&str, &str)]) -> String {
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(h.auth_probe())
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_run_without_a_credential_is_refused_before_the_install() {
        let claude = harness::harness("claude-code").unwrap();
        let codex = harness::harness("openai-codex").unwrap();
        let home = std::env::temp_dir().join(format!("cua-auth-probe-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        // Nothing: refused, naming the keys and how they reach a run.
        let p = probe(claude, &home, &[]);
        if p == "login" {
            // A host Keychain sign-in (macOS) answers the probe; covered below.
        } else {
            assert_eq!(p, harness::PROBE_NONE);
            let e = credential_check(claude, Some(&p)).unwrap_err().to_string();
            assert!(
                e.contains("ANTHROPIC_API_KEY") && e.contains("env_from_host"),
                "{e}"
            );
            assert!(
                e.contains("Authentication required")
                    && e.contains("`~/.cua/bin/claude` inside the Space"),
                "{e}"
            );
            assert!(
                e.contains("Connect Anthropic in Cua Spaces → Settings → Connections"),
                "{e}"
            );
        }
        let p = probe(codex, &home, &[]);
        assert_eq!(p, harness::PROBE_NONE);
        let e = credential_check(codex, Some(&p)).unwrap_err().to_string();
        assert!(
            e.contains("OPENAI_API_KEY") && e.contains("--env-from-host"),
            "{e}"
        );
        assert!(
            e.contains("Connect OpenAI in Cua Spaces → Settings → Connections"),
            "{e}"
        );
        // A key in the guest environment, or a sign-in file: allowed.
        assert_eq!(
            probe(codex, &home, &[("CODEX_API_KEY", "k")]),
            "env:CODEX_API_KEY"
        );
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex/auth.json"), "{}").unwrap();
        assert_eq!(probe(codex, &home, &[]), "login");
        assert_eq!(credential_check(codex, Some("login")).unwrap(), None);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(home.join(".claude/.credentials.json"), "{}").unwrap();
        assert_eq!(probe(claude, &home, &[]), "login");
        let _ = std::fs::remove_dir_all(&home);
        // A probe that could not run decides nothing.
        assert_eq!(credential_check(codex, None).unwrap(), None);
        // Every harness lists the files of its own setup, so each is refused
        // before the install when it has neither a key nor one of them.
        for h in harness::HARNESSES.iter().filter(|h| h.logins.is_some()) {
            let e = credential_check(h, Some("none")).unwrap_err();
            assert!(matches!(e, Error::NoCredential(_)), "{}", h.id);
            let typed = crate::failure::classify(h.id, &e.to_string());
            assert_eq!(
                typed.class,
                crate::failure::FailureClass::NeedsConnect,
                "{}",
                h.id
            );
        }
        // The subscription sign-ins stay with Claude Code and Codex.
        let hermes = harness::harness("hermes").unwrap();
        assert!(!hermes.keys.contains(&"CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(!hermes.keys.contains(&"CODEX_AUTH_JSON"));
        for h in harness::HARNESSES.iter().filter(|h| h.id != "claude-code") {
            assert!(!h.keys.contains(&"CLAUDE_CODE_OAUTH_TOKEN"), "{}", h.id);
        }
        // A harness added without a list of its own files only gets a note.
        let open = Harness {
            logins: None,
            ..*harness::harness("goose").unwrap()
        };
        let note = credential_check(&open, Some("none")).unwrap().unwrap();
        assert!(note.contains("OPENAI_API_KEY"), "{note}");
    }

    #[test]
    fn a_passed_key_or_an_endpoint_skips_the_probe() {
        let h = harness::harness("claude-code").unwrap();
        assert!(needs_probe(h, &RunOptions::default()));
        let mut o = RunOptions::default();
        o.env.insert("ANTHROPIC_API_KEY".into(), "k".into());
        assert!(!needs_probe(h, &o));
        o.env.insert("ANTHROPIC_API_KEY".into(), String::new());
        assert!(needs_probe(h, &o));
        let o = RunOptions {
            endpoint: Some(Endpoint {
                base_url: "http://proxy".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!needs_probe(h, &o));
    }

    #[test]
    fn a_keyless_saved_hermes_endpoint_skips_the_probe() {
        let connected = cua_connections::Connected {
            provider: "custom".into(),
            fields: BTreeMap::from([
                ("base_url".into(), "http://localhost:8000/v1".into()),
                ("model".into(), "qwen".into()),
                ("wire".into(), "openai-chat".into()),
            ]),
            ..Default::default()
        };
        let picks = cua_connections::hermes::select(&[connected], &|_| false);
        let opts = RunOptions {
            hermes_config: cua_connections::hermes::config_yaml(&picks),
            ..Default::default()
        };
        let hermes = harness::harness("hermes").unwrap();
        assert!(opts.hermes_config.is_some());
        assert!(opts.env.is_empty() && opts.endpoint.is_none());
        assert!(!needs_probe(hermes, &opts));
        assert!(needs_probe(hermes, &RunOptions::default()));
        assert!(needs_probe(harness::harness("opencode").unwrap(), &opts));
    }

    /// Every MCP session of one run names the run, so the guest draws one
    /// cursor for it (cua-spacesd `/mcp` keys the driver session by it).
    #[test]
    fn the_guest_mcp_names_the_run() {
        let g = SpacesdMcp {
            url: "http://127.0.0.1:3211/mcp".into(),
            token: Some("t0ken".into()),
        };
        let s = g.server_for("run-84a8dc1f");
        assert_eq!(s.name, "cua-driver");
        assert_eq!(s.url.as_deref(), Some("http://127.0.0.1:3211/mcp"));
        assert_eq!(s.headers["Authorization"], "Bearer t0ken");
        assert_eq!(s.headers[AGENT_SESSION_HEADER], "run-84a8dc1f");
        let anonymous = SpacesdMcp { token: None, ..g };
        assert_eq!(
            anonymous
                .server_for("run-1")
                .headers
                .keys()
                .collect::<Vec<_>>(),
            vec![AGENT_SESSION_HEADER]
        );
    }

    #[test]
    fn run_ids_and_env_names_are_validated_before_they_reach_a_shell() {
        assert!(valid_run_id("run-84a8dc1f").is_ok());
        for bad in ["", "../x", "a b", "run;rm", &"x".repeat(65)] {
            assert!(valid_run_id(bad).is_err(), "{bad}");
        }
        assert!(valid_env_name("ANTHROPIC_API_KEY").is_ok());
        for bad in ["", "A-B", "1X", "A B", "X;rm"] {
            assert!(valid_env_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_status_ladder() {
        let s = |st: &str| json!({"status": st});
        assert_eq!(classify(&s("running"), Some(true)).0, RunStatus::Running);
        assert_eq!(classify(&s("installing"), Some(true)).1, "installing");
        assert_eq!(classify(&s("idle"), Some(true)).0, RunStatus::Idle);
        assert_eq!(classify(&s("exited"), Some(false)).0, RunStatus::Idle);
        assert_eq!(classify(&s("failed"), Some(false)).0, RunStatus::Failed);
        assert_eq!(classify(&s("running"), Some(false)).0, RunStatus::Crashed);
        assert_eq!(classify(&Value::Null, Some(false)).0, RunStatus::Crashed);
        assert_eq!(classify(&s("running"), None).0, RunStatus::Unknown);
    }

    #[test]
    fn a_follow_up_is_accepted_only_when_it_starts_the_next_turn() {
        let accepts = |st: &str, alive| {
            let (status, _, _) = classify(&json!({"status": st}), alive);
            accepts_message(status)
        };
        assert!(accepts("idle", Some(true)), "waiting for a follow-up");
        assert!(accepts("exited", Some(false)), "resumes the session");
        assert!(accepts("running", Some(false)), "crashed: restarts");
        assert!(accepts("failed", Some(false)), "failed: send restarts it");
        for st in ["running", "installing", "starting", ""] {
            assert!(!accepts(st, Some(true)), "{st:?}: a turn is in flight");
        }
        assert!(!accepts("idle", None), "unknown: could not be read");
    }

    #[test]
    fn a_recorded_run_summarizes_to_its_final_message() {
        let raw = include_str!("../tests/fixtures/recorded/claude-agent-acp-0.81.1.events.jsonl");
        let evs = events::page(raw.as_bytes(), 0, usize::MAX).events;
        let r = summarize("run-1", RunStatus::Idle, &evs);
        assert_eq!(r.turn, 1);
        assert!(
            r.text.contains("Done. Last tool output: hello-from-mock"),
            "{}",
            r.text
        );
        assert_eq!(r.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(r.tool_calls, 1);
        assert!(r.usage.is_some());
    }

    fn log(lines: &[Value]) -> Vec<AgentEvent> {
        let raw: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let evs = events::page(raw.as_bytes(), 0, usize::MAX).events;
        assert_eq!(evs.len(), lines.len());
        evs
    }

    #[test]
    fn a_subagents_words_are_not_the_result() {
        let evs = log(&[
            json!({"seq": 1, "turn": 1, "type": "update", "update": {
                "_meta": {"claudeCode": {"parentToolUseId": "toolu_1"}},
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "I am the subagent. "}}}),
            json!({"seq": 2, "turn": 1, "type": "update", "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "All done."}}}),
        ]);
        assert_eq!(summarize("run-1", RunStatus::Idle, &evs).text, "All done.");
    }

    #[test]
    fn a_result_has_the_error_of_its_own_turn_only() {
        let evs = log(&[
            json!({"seq": 1, "turn": 1, "type": "error", "message": "signed out"}),
            json!({"seq": 2, "turn": 1, "type": "turn_ended", "stopReason": "error"}),
            json!({"seq": 3, "turn": 2, "type": "turn_started", "prompt": "again"}),
            json!({"seq": 4, "turn": 2, "type": "turn_ended", "stopReason": "end_turn"}),
        ]);
        let failed = summarize("run-1", RunStatus::Idle, &evs[..2]);
        assert_eq!(failed.error.as_deref(), Some("signed out"));
        assert_eq!(summarize("run-1", RunStatus::Idle, &evs).error, None);
    }

    /// Every run's environment names the run, so a Cua program inside it
    /// records no agent runs of its own (the host that started it does).
    #[test]
    fn launch_script_names_the_run() {
        let s = Agents::launch_script(
            "/root",
            &harness::HARNESSES[0],
            "/root/.cua/agents/run-1a2b3c4d",
            "/root/.cua/tools/cua-runner/x",
            false,
            None,
            &[],
        )
        .unwrap();
        let line = s
            .lines()
            .find(|l| l.starts_with("export CUA_AGENT_RUN_ID="))
            .expect("exported");
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("{line}; printf %s \"$CUA_AGENT_RUN_ID\""))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "run-1a2b3c4d");
    }

    /// The launcher is valid shell and never embeds a secret.
    #[test]
    fn launch_scripts_parse() {
        for h in harness::HARNESSES {
            let s = Agents::launch_script(
                "/root",
                h,
                "/root/.cua/agents/run-1",
                "/root/.cua/tools/cua-runner/x",
                true,
                Some(("https://github.com/o/r", Some("main"), "/w")),
                &["[ -e \"$HOME/x\" ] && ln -sf \"$HOME/x\" /r/y; true".to_string()],
            )
            .unwrap();
            let out = std::process::Command::new("/bin/sh")
                .arg("-n")
                .arg("-c")
                .arg(&s)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}: {}",
                h.id,
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// CUA-4002: a step stopped at its timeout said "guest command failed
    /// (None)". It says what happened, and an agent folder on a Cua Volume
    /// that does not answer says that.
    #[test]
    fn a_failed_step_says_what_happened_in_plain_words() {
        use cua_spacesd_client::ExitStatus;
        let t = Duration::from_secs(30);
        let timed_out = ExitStatus {
            timed_out: true,
            ..Default::default()
        };
        let stopped = guest_command_failed(&timed_out, "", t);
        assert_eq!(
            stopped,
            "a step on the computer didn't finish within 30 s, so it was stopped"
        );
        assert!(!stopped.contains("None"));
        let exit1 = ExitStatus {
            code: Some(1),
            ..Default::default()
        };
        assert_eq!(
            guest_command_failed(&exit1, "mkdir: x: Input/output error\n", t),
            "a step on the computer failed (exit code 1): mkdir: x: Input/output error"
        );
        let missing = ExitStatus {
            error: Some("executable not found: umask".into()),
            ..Default::default()
        };
        assert_eq!(
            guest_command_failed(&missing, "", t),
            "a step on the computer couldn't run (executable not found: umask)"
        );
        let killed = ExitStatus {
            signal_name: Some("KILL".into()),
            ..Default::default()
        };
        assert!(guest_command_failed(&killed, "", t).ends_with("was stopped (SIGKILL)"));
        assert!(!guest_command_failed(&ExitStatus::default(), "", t).contains("None"));
        let mac = folders_failed(
            "/Users/ada/Cua Volume/agents/claude",
            Error::Step(stopped.clone()),
        )
        .to_string();
        assert!(
            mac.starts_with("Couldn't open the agent's folder on Cua Volume"),
            "{mac}"
        );
        assert!(
            mac.contains("sync with your other computers is stalled"),
            "{mac}"
        );
        assert!(!mac.contains("guest command failed"), "{mac}");
        let linux = folders_failed("/volume/agents/claude", Error::Step(stopped.clone()));
        assert!(linux.to_string().contains("Cua Volume isn't answering"));
        let local = folders_failed("/home/cua/.cua/runs/run-1/work", Error::Step(stopped));
        assert!(
            local
                .to_string()
                .starts_with("Couldn't create the agent's folders on this computer")
        );
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;

    fn clone_script(repo: &str) -> String {
        Agents::launch_script(
            "/root",
            &harness::HARNESSES[0],
            "/tmp/run-1",
            "/r",
            false,
            Some((repo, None, "/w")),
            &[],
        )
        .unwrap()
    }

    #[test]
    fn a_repo_is_never_an_option_of_git() {
        let s = clone_script("--upload-pack=touch /tmp/x");
        assert!(s.contains("-- '--upload-pack=touch /tmp/x' /w"), "{s}");
    }

    /// The notice is a line of the event log, which clients show.
    #[test]
    fn the_clone_notice_is_json_without_the_repos_credentials() {
        for (repo, shown) in [
            (
                "https://user:tok-secret@git.example/o/r",
                "https://git.example/o/r",
            ),
            ("/a \"b\"\\c", "/a \"b\"\\c"),
            ("git@git.example:o/r", "git@git.example:o/r"),
        ] {
            let s = clone_script(repo);
            let notice = s
                .lines()
                .find_map(|l| l.strip_prefix("cua_event notice "))
                .unwrap();
            // As the shell unquotes it.
            let text = notice.trim_matches('\'').replace("'\"'\"'", "'");
            let v: Value = serde_json::from_str(&format!("\"{text}\"")).unwrap();
            assert_eq!(v, format!("cloning {shown}"));
        }
    }

    #[test]
    fn debug_output_names_secrets_without_their_values() {
        let server = McpServer {
            name: "docs".into(),
            url: Some("https://u:url-secret@mcp.example".into()),
            headers: BTreeMap::from([("Authorization".into(), "header-secret".into())]),
            env: BTreeMap::from([("TOKEN".into(), "server-secret".into())]),
            ..Default::default()
        };
        let opts = RunOptions {
            repo: Some("https://repo-secret@git.example/o/r".into()),
            env: BTreeMap::from([("ANTHROPIC_API_KEY".into(), "key-secret".into())]),
            mcp_servers: vec![server],
            durable: Some(Default::default()),
            ..Default::default()
        };
        let mut said = format!("{opts:?}");
        // A durable driver takes no repo.
        let opts = RunOptions { repo: None, ..opts };
        let spec = crate::durable::durable_driver_spec("claude-code", "hi", &opts).unwrap();
        said.push_str(&format!("{spec:?}"));
        assert!(!said.contains("-secret"), "{said}");
        assert!(said.contains("ANTHROPIC_API_KEY") && said.contains("Authorization"));
    }
}

#[cfg(test)]
mod lines_tests {
    use super::*;

    #[test]
    fn output_in_pieces_keeps_its_characters_and_its_size_in_bounds() {
        let mut l = Lines::default();
        assert!(l.push(b"caf\xc3").is_empty());
        assert_eq!(l.push(b"\xa9\nnext"), ["caf\u{e9}\n"]);
        for _ in 0..100 {
            assert!(l.push(&[b'x'; 4096]).is_empty());
        }
        assert!(l.part.len() <= LINE_MAX);
        assert_eq!(l.push(b"\nok\n").last().unwrap(), "ok\n");
    }
}
