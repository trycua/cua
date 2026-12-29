//! Agent onboarding for cua: detect installed AI coding agents, install the
//! bundled cua skills into their skills directories, and configure the cua
//! MCP server (`cua mcp`) in their MCP configs.
//!
//! - Data-driven: [`registry::AGENTS`] lists each agent's detection hints,
//!   user-scope skills directory and MCP config (path, format, key path,
//!   entry shape), taken from the agent's official docs.
//! - Safe edits: configs are parsed and edited structurally (JSONC through a
//!   concrete syntax tree, TOML through toml_edit, YAML by a verified line
//!   splice), so comments, formatting and every other server are kept. A malformed file is reported and left
//!   untouched. The first write to a file takes a timestamped, owner-only
//!   backup, and another if that one is gone before a later write; writes are
//!   atomic and keep permissions and symlinks.
//! - Reversible: `~/.cua/agent-setup.json` records exactly what cua wrote,
//!   and [`AgentSetup::remove`] undoes only that.
//! - Host-safe: everything resolves from a [`HostEnv`] (HOME, XDG and agent
//!   overrides, PATH, app folders), so tests run against a temporary home.

pub mod claude_login;
pub mod config;
pub mod connection;
pub mod driver;
mod edit;
mod fsutil;
pub mod registry;
pub mod signin;
pub mod skills;
mod state;

pub use connection::{
    ConnectionReport, ConnectionRow, ConnectionState, ImportState, ImportedSignIn, McpState,
    Problem, ProblemAction, SignInCopy, SignInVault, SignedInState, StatusOptions,
};
pub use cua_home::channel::CuaChannel;
pub use edit::Format;
pub use fsutil::hash_dir;
pub use registry::{AGENTS, AgentSpec};
pub use signin::CopyRefusal;
pub use skills::Skill;

/// Reads entry `name` under `key_path` of config `text` (tooling, tests).
#[doc(hidden)]
pub fn edit_get(
    format: Format,
    file: &Path,
    text: &str,
    key_path: &[&str],
    name: &str,
) -> Result<Option<Value>> {
    edit::get(format, file, text, key_path, name)
}

/// Ordered entry fields as one JSON object (tooling, tests).
#[doc(hidden)]
pub fn edit_value(fields: &[(String, Value)]) -> Value {
    Value::Object(fields.iter().cloned().collect())
}

use registry::McpSpec;
use serde::Serialize;
use serde_json::Value;
use state::{McpRecord, SkillRecord, State, StateTx};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// Whether the config file at `path` holds nothing but its servers object
/// (`mcpServers`, `mcp_servers`): what cua writes into a file the agent never
/// created. Unreadable or unparsable (comments, another format): no.
fn holds_only_servers(path: &Path, m: &McpSpec) -> bool {
    let Some(key) = m.key_path.first() else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    if text.trim().is_empty() {
        return true;
    }
    match m.format {
        Format::Json => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.as_object().map(|o| o.keys().all(|k| k == key)))
            .unwrap_or(false),
        Format::Toml => text
            .parse::<toml_edit::DocumentMut>()
            .is_ok_and(|d| d.as_table().iter().all(|(k, _)| k == *key)),
        Format::Yaml => false,
    }
}

/// Errors.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// I/O failure on a path.
    #[error("{path}: {source}")]
    Io {
        /// Path.
        path: PathBuf,
        /// Cause.
        source: std::io::Error,
    },
    /// A config file could not be parsed or has an unexpected shape; it was
    /// left untouched.
    #[error("{path} was left unchanged: {detail}")]
    Malformed {
        /// Path.
        path: PathBuf,
        /// What is wrong.
        detail: String,
    },
    /// Bad input.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// Bug.
    #[error("internal: {0}")]
    Internal(String),
}

impl Error {
    pub(crate) fn io(path: &Path, source: std::io::Error) -> Self {
        Error::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Result alias.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Host OS family (path conventions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    /// macOS.
    MacOs,
    /// Windows.
    Windows,
    /// Linux and other Unix.
    Linux,
}

impl Os {
    /// This build's OS.
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Os::MacOs
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Linux
        }
    }
}

/// Everything detection and path resolution read from the host.
#[derive(Clone, Debug)]
pub struct HostEnv {
    /// Home directory.
    pub home: PathBuf,
    /// Environment variables consulted (`XDG_CONFIG_HOME`, `APPDATA`,
    /// `CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `CUA_HOME`, ...).
    pub vars: BTreeMap<String, String>,
    /// Directories searched for agent binaries.
    pub path: Vec<PathBuf>,
    /// Folders searched for macOS app bundles.
    pub app_dirs: Vec<PathBuf>,
    /// OS family.
    pub os: Os,
    /// Whether an agent's own CLI may be run to write its config
    /// ([`registry::OwnerCli`]). Off for isolated environments.
    pub run_agent_clis: bool,
    /// Which Cua Spaces build this runs for. It names what is written into
    /// the agents' configs (the MCP server `cua` or `cua-local`, the skills
    /// `cua-spaces` or `cua-spaces-local`) and the folder of the state
    /// (`~/.cua` or `~/.cua-local`), so Local never replaces Stable's.
    pub channel: CuaChannel,
}

/// How long [`AgentSetup::sign_in`] waits to see the agent's own login stop
/// at once with an error.
const SIGN_IN_EARLY_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

const VARS: &[&str] = &[
    "XDG_CONFIG_HOME",
    "APPDATA",
    "LOCALAPPDATA",
    "CUA_HOME",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "USER",
    "CODEX_HOME",
    "GEMINI_CLI_HOME",
    "CLINE_DATA_DIR",
    "OPENCLAW_STATE_DIR",
    "OPENCODE_CONFIG_DIR",
    "PI_CODING_AGENT_DIR",
    "COPILOT_HOME",
    "HERMES_HOME",
];

impl HostEnv {
    /// Ordered fallback binary directories for this environment's OS, searched after PATH.
    pub fn well_known_bin_dirs(&self) -> Vec<PathBuf> {
        if self.os == Os::Windows {
            let appdata = self
                .var("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| join_rel(&self.home, "AppData/Roaming"));
            vec![
                join_rel(&self.home, ".local/bin"),
                appdata.join("npm"),
                join_rel(&self.home, ".bun/bin"),
                join_rel(&self.home, ".cargo/bin"),
            ]
        } else {
            vec![
                join_rel(&self.home, ".local/bin"),
                join_rel(&self.home, ".claude/local"),
                join_rel(&self.home, ".npm-global/bin"),
                join_rel(&self.home, ".bun/bin"),
                join_rel(&self.home, ".cargo/bin"),
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/usr/local/bin"),
            ]
        }
    }

    /// The real environment: `$HOME` (or `%USERPROFILE%`), `$PATH`, the
    /// agent override variables, `/Applications` and `~/Applications`
    /// (or `$CUA_AGENT_APP_DIRS`), and the usual install dirs after PATH
    /// (or `$CUA_AGENT_BIN_DIRS`).
    pub fn current() -> Self {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let vars = VARS
            .iter()
            .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
            .collect();
        let os = Os::current();
        let path: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        // `CUA_AGENT_APP_DIRS` (a path list, empty for none) replaces the
        // app folders, so hermetic runs do not see the host's apps.
        let app_dirs = match std::env::var_os("CUA_AGENT_APP_DIRS") {
            Some(v) => std::env::split_paths(&v)
                .filter(|p| !p.as_os_str().is_empty())
                .collect(),
            None if os == Os::MacOs => {
                vec![PathBuf::from("/Applications"), home.join("Applications")]
            }
            None => vec![],
        };
        let mut env = HostEnv {
            home,
            vars,
            path,
            app_dirs,
            os,
            run_agent_clis: true,
            channel: CuaChannel::current(),
        };
        // A GUI app (Cua Spaces from the Dock) runs without the user's
        // shell PATH, so an agent installed under a user bin dir would look
        // missing. Search the usual install dirs after the real PATH.
        // `CUA_AGENT_BIN_DIRS` (a path list, empty for none) replaces them,
        // like `CUA_AGENT_APP_DIRS` does for apps: a hermetic run with a
        // reduced PATH would otherwise still find the host's agents under
        // `/opt/homebrew/bin` or `/usr/local/bin`.
        let fallback = match std::env::var_os("CUA_AGENT_BIN_DIRS") {
            Some(v) => std::env::split_paths(&v)
                .filter(|p| !p.as_os_str().is_empty())
                .collect(),
            None => env.well_known_bin_dirs(),
        };
        for dir in fallback {
            if !env.path.contains(&dir) {
                env.path.push(dir);
            }
        }
        env
    }

    /// A hermetic environment rooted at `home`: no variables, no PATH, apps
    /// only under `home/Applications`, no agent CLIs run. Tests add what
    /// they need.
    pub fn isolated(home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        HostEnv {
            app_dirs: vec![home.join("Applications")],
            home,
            vars: BTreeMap::new(),
            path: vec![],
            os: Os::current(),
            run_agent_clis: false,
            channel: CuaChannel::Stable,
        }
    }

    /// This environment for `channel` (a Local app's, in tests).
    pub fn with_channel(mut self, channel: CuaChannel) -> Self {
        self.channel = channel;
        self
    }

    /// A non-empty variable.
    pub fn var(&self, k: &str) -> Option<&str> {
        self.vars
            .get(k)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    /// The folders of [`HostEnv::path`] programs are run from. A relative one
    /// (`.`, or the empty entry in `a::b`) is whatever folder cua happens to
    /// run in, for example a repository someone else wrote.
    fn bin_dirs(&self) -> impl Iterator<Item = &PathBuf> {
        self.path.iter().filter(|d| d.is_absolute())
    }

    /// `PATH` for the programs cua runs.
    pub(crate) fn path_var(&self) -> Option<std::ffi::OsString> {
        std::env::join_paths(self.bin_dirs()).ok()
    }

    /// The absolute path of `bin` on [`HostEnv::path`].
    pub fn which(&self, bin: &str) -> Option<PathBuf> {
        let exts: &[&str] = if self.os == Os::Windows {
            &[".exe", ".cmd", ".bat", ""]
        } else {
            &[""]
        };
        for dir in self.bin_dirs() {
            for ext in exts {
                let p = dir.join(format!("{bin}{ext}"));
                if is_executable(&p) {
                    return Some(p);
                }
            }
        }
        None
    }

    /// `$CUA_HOME`, else the channel's home: `~/.cua`, or `~/.cua-local` for
    /// Local ([`CuaChannel::home_dir_name`]).
    pub fn cua_home(&self) -> PathBuf {
        self.var("CUA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.home.join(self.channel.home_dir_name()))
    }
}

/// `base` plus a `/`-separated relative path, one component at a time, so
/// the result uses the platform separator throughout. (`home.join("a/b")`
/// on Windows leaves a mixed `home\a/b`, which then shows up in configs.)
pub(crate) fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    p.extend(rel.split('/').filter(|c| !c.is_empty()));
    p
}

fn is_executable(p: &Path) -> bool {
    let Ok(m) = std::fs::metadata(p) else {
        return false;
    };
    if !m.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    true
}

/// The MCP server cua registers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct McpServer {
    /// Server name in the agent's config (`cua`).
    pub name: String,
    /// Launch command (an absolute `cua` path when known).
    pub command: String,
    /// Arguments (`["mcp"]`).
    pub args: Vec<String>,
    /// Extra environment.
    pub env: BTreeMap<String, String>,
}

/// The server name cua registers under.
pub const MCP_SERVER_NAME: &str = "cua";

/// The server name cua-driver (background computer-use) registers under.
pub const DRIVER_MCP_SERVER_NAME: &str = "cua-driver";

/// The bundled skill that teaches agents cua-driver.
pub const DRIVER_SKILL: &str = "cua-driver";

/// Whether `name` (an MCP server or a skill folder) belongs to Cua Driver,
/// not to Cua Spaces: `cua-driver`, and its siblings `cua-driver-local` (the
/// Local channel's skill copy and driver) and `cua-driver-rs` (the old skill
/// pack name). `cua agents remove` leaves them in place unless asked
/// ([`RemoveOptions::include_cua_driver`]): Cua Driver is a separate product
/// with its own uninstaller, and uninstalling Cua Spaces must not break the
/// user's agents' computer-use.
pub fn is_cua_driver_name(name: &str) -> bool {
    name == DRIVER_MCP_SERVER_NAME || name.starts_with("cua-driver-")
}

/// The name the retired Spaces Python MCP server (`spaces_mcp.py`, replaced
/// by `cua daemon mcp`) was registered under by older Spaces app builds.
pub const LEGACY_SPACES_MCP_NAME: &str = "cua-spaces";

impl McpServer {
    /// `command mcp` under the name `cua`.
    pub fn new(command: impl Into<String>) -> Self {
        McpServer {
            name: MCP_SERVER_NAME.into(),
            command: command.into(),
            args: vec!["mcp".into()],
            env: BTreeMap::new(),
        }
    }

    /// Adds an environment variable.
    pub fn with_env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.env.insert(k.into(), v.into());
        self
    }

    /// `command mcp` under the name the channel registers: `cua`, or
    /// `cua-local` for Local ([`CuaChannel::mcp_server_name`]).
    pub fn for_channel(channel: CuaChannel, command: impl Into<String>) -> Self {
        McpServer {
            name: channel.mcp_server_name().into(),
            ..McpServer::new(command)
        }
    }

    /// `cua mcp` (`cua-local mcp` for Local), with the channel's CLI
    /// resolved to an absolute path on `env`'s PATH (GUI agents often run
    /// without the user's shell PATH), else its bare name.
    pub fn default_for(env: &HostEnv) -> Self {
        let cli = env.channel.cli_name();
        let cmd = env
            .which(cli)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| cli.into());
        McpServer::for_channel(env.channel, cmd)
    }
}

impl McpServer {
    /// `command mcp` under the name `cua-driver`: the cua-driver MCP server
    /// agents use for background computer-use.
    pub fn driver(command: impl Into<String>) -> Self {
        McpServer {
            name: DRIVER_MCP_SERVER_NAME.into(),
            ..McpServer::new(command)
        }
    }

    /// `cua-driver mcp`, with `cua-driver` resolved to an absolute path
    /// ([`driver::locate`]: `env`'s PATH, `~/.local/bin` where cua-driver's
    /// installer links it, then `CuaDriver.app`; GUI apps often run without
    /// the user's shell PATH), else the bare name, which
    /// [`AgentSetup::setup_cua_driver`] refuses to write.
    pub fn driver_for(env: &HostEnv) -> Self {
        let cmd = driver::locate(env)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "cua-driver".into());
        McpServer::driver(cmd)
    }
}

/// Whether a launch command is the channel's cua binary: for Stable `cua`,
/// `/x/bin/cua`, `cua.exe`; for Local `cua-local` (`cua-local.exe`), or the
/// `cua` inside `Cua Spaces Local.app`. A Stable `cua` is not Local's, and
/// the reverse.
fn is_cua_command(cmd: &str, channel: CuaChannel) -> bool {
    let base = cmd.rsplit(['/', '\\']).next().unwrap_or(cmd);
    match channel {
        CuaChannel::Stable => {
            matches!(base, "cua" | "cua.exe" | "cua-spaces" | "cua-spaces.exe")
        }
        CuaChannel::Local => {
            base == "cua-local"
                || base == "cua-local.exe"
                || CuaChannel::path_is_local(Path::new(cmd))
        }
    }
}

/// Detection result for one agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AgentStatus {
    /// Registry id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Whether the agent looks installed.
    pub installed: bool,
    /// What gave it away (`bin:/usr/local/bin/claude`, `dir:~/.codex`, ...).
    pub evidence: Vec<String>,
    /// User skills directory, when supported.
    pub skills_dir: Option<PathBuf>,
    /// User MCP config file, when supported.
    pub mcp_config: Option<PathBuf>,
    /// Config syntax.
    pub mcp_format: Option<Format>,
    /// A `cua` server launching a cua binary is configured.
    pub cua_configured: bool,
    /// That entry is the one cua wrote (recorded in agent-setup.json).
    pub cua_managed: bool,
    /// A `cua-driver` server (background computer-use) is configured.
    pub cua_driver_configured: bool,
    /// Bundled skills present in the skills directory.
    pub skills_installed: Vec<String>,
    /// Installed bundled skills whose content differs from this build's.
    pub skills_outdated: Vec<String>,
    /// A problem reading the MCP config (malformed file, ...).
    pub error: Option<String>,
    /// What could not be verified from official docs.
    pub unverified: Option<String>,
    /// The account the agent signs in with on its own ("ChatGPT"), when
    /// cua can see that sign-in ([`registry::LoginSpec`]).
    pub sign_in: Option<String>,
    /// That sign-in is on this computer (its file is there and not empty).
    pub signed_in: bool,
}

/// What happened to one target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// Written where nothing was.
    Created,
    /// Replaced or edited.
    Updated,
    /// Already as wanted.
    Unchanged,
    /// Removed (or the previous entry restored).
    Removed,
    /// Deliberately left alone (see detail).
    Skipped,
    /// Error (see detail); the target was left untouched.
    Failed,
}

/// What an operation did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// A skill folder.
    Skill,
    /// An MCP config entry.
    Mcp,
}

/// One target's outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Outcome {
    /// Agents served by this target.
    pub agents: Vec<String>,
    /// Kind.
    pub target: Target,
    /// Skill name or MCP server name.
    pub item: String,
    /// Skill folder or config file.
    pub path: PathBuf,
    /// Result.
    pub change: Change,
    /// Explanation.
    pub detail: String,
    /// Backup taken before this write.
    pub backup: Option<PathBuf>,
}

impl Outcome {
    /// Whether this is a failure.
    pub fn failed(&self) -> bool {
        self.change == Change::Failed
    }
}

/// Which parts [`AgentSetup::remove`] undoes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parts {
    /// Skill folders.
    pub skills: bool,
    /// MCP entries.
    pub mcp: bool,
}

impl Parts {
    /// Both.
    pub const ALL: Parts = Parts {
        skills: true,
        mcp: true,
    };
}

/// The `Skipped` detail of a Cua Driver entry `remove` leaves in place.
pub const KEPT_CUA_DRIVER: &str = "Cua Driver's; --include-cua-driver removes it";

/// How [`AgentSetup::remove_with`] runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemoveOptions {
    /// Also remove Cua Driver's entries (the `cua-driver` MCP server and
    /// skill, [`is_cua_driver_name`]). Off by default: they are not Cua
    /// Spaces', and they stay.
    pub include_cua_driver: bool,
    /// Change nothing: return the outcomes a real run would produce.
    pub dry_run: bool,
}

/// The onboarding engine.
#[derive(Clone, Debug)]
pub struct AgentSetup {
    env: HostEnv,
    state_path: PathBuf,
}

impl AgentSetup {
    /// On `env`; state in `<cua home>/agent-setup.json`.
    pub fn new(env: HostEnv) -> Self {
        let state_path = env.cua_home().join("agent-setup.json");
        AgentSetup { env, state_path }
    }

    /// On the real environment.
    pub fn from_env() -> Self {
        Self::new(HostEnv::current())
    }

    /// The environment.
    pub fn env(&self) -> &HostEnv {
        &self.env
    }

    /// The state file.
    pub fn state_path(&self) -> &Path {
        &self.state_path
    }

    /// The bundled default skills, as this channel installs them (Local's
    /// carry `-local` names: [`CuaChannel::skill_install_name`]).
    pub fn bundled_skills(&self) -> Vec<Skill> {
        skills::bundled_for(self.env.channel)
    }

    /// Resolves an agent selection: `all` (installed agents), `none`, or a
    /// comma-separated list of ids/aliases. Unknown ids are an error.
    pub fn select(&self, selection: &str) -> Result<Vec<String>> {
        let s = selection.trim();
        match s {
            "" | "none" => Ok(vec![]),
            "all" => Ok(self
                .detect()
                .into_iter()
                .filter(|a| a.installed)
                .map(|a| a.id)
                .collect()),
            _ => {
                let mut out = Vec::new();
                for id in s.split(',').map(str::trim).filter(|x| !x.is_empty()) {
                    let a = registry::find(id).ok_or_else(|| {
                        Error::InvalidArgument(format!(
                            "unknown agent {id:?}; known: {}",
                            AGENTS.iter().map(|a| a.id).collect::<Vec<_>>().join(", ")
                        ))
                    })?;
                    if !out.contains(&a.id.to_string()) {
                        out.push(a.id.to_string());
                    }
                }
                Ok(out)
            }
        }
    }

    fn specs(&self, agents: &[String]) -> Result<Vec<&'static AgentSpec>> {
        agents
            .iter()
            .map(|id| {
                registry::find(id)
                    .ok_or_else(|| Error::InvalidArgument(format!("unknown agent {id:?}")))
            })
            .collect()
    }

    fn mcp_file(&self, m: &McpSpec) -> PathBuf {
        m.alt_files
            .iter()
            .map(|l| l.resolve(&self.env))
            .find(|p| p.exists())
            .unwrap_or_else(|| m.file.resolve(&self.env))
    }

    /// Whether `marker` (one of `a`'s markers) holds only what cua's own
    /// setup writes there: an MCP config file cua created with nothing but
    /// its servers in it, or a folder with nothing but that file and the
    /// skills folder (an empty folder is not). Cua's setup must not make an agent look installed
    /// (Claude Code "Ready" on a Mac without it, after `~/.claude.json` and
    /// `~/.claude/skills` were written).
    fn only_cua_wrote(&self, marker: &Path, a: &registry::AgentSpec) -> bool {
        let mcp = a.mcp.as_ref().map(|m| (self.mcp_file(m), m));
        let skills = a.skills.map(|l| l.resolve(&self.env));
        let cua_config = |f: &Path| {
            mcp.as_ref()
                .is_some_and(|(file, m)| file == f && holds_only_servers(f, m))
        };
        if marker.is_file() {
            return cua_config(marker);
        }
        let Ok(entries) = std::fs::read_dir(marker) else {
            return false;
        };
        // An empty folder is the agent's (cua writes something into each).
        let mut cua_only = false;
        for e in entries.flatten() {
            let p = e.path();
            if e.file_name() == ".DS_Store" {
                continue;
            }
            if !(cua_config(&p) || skills.as_ref().is_some_and(|s| s.starts_with(&p))) {
                return false;
            }
            cua_only = true;
        }
        cua_only
    }

    /// Detects every registry agent (read-only).
    pub fn detect(&self) -> Vec<AgentStatus> {
        let state = State::load(&self.state_path).unwrap_or_default();
        let bundled = self.bundled_skills();
        AGENTS
            .iter()
            .map(|a| self.detect_one(a, &state, &bundled))
            .collect()
    }

    /// Starts `agent`'s own sign-in on this computer (`codex login` and
    /// `claude auth login` open the browser; Hermes asks which provider, so
    /// it runs in Terminal). It returns once the command is running;
    /// [`AgentSetup::detect`] reports `signed_in` when it is done. cua never
    /// reads or copies the sign-in, so every computer signs in on its own.
    /// A sign-in already waiting is not started twice. A command that fails
    /// to start, or stops with an error within a few seconds, is an error
    /// in plain words (its own last line included), never silence.
    pub fn sign_in(&self, agent: &str) -> Result<()> {
        let a = registry::find(agent)
            .ok_or_else(|| Error::InvalidArgument(format!("unknown agent {agent:?}")))?;
        let login = signin::login_command(a.id).ok_or_else(|| {
            Error::InvalidArgument(format!("{} has no sign-in cua can start", a.name))
        })?;
        if !self.env.run_agent_clis {
            return Err(Error::InvalidArgument(
                "agent commands are off in this environment".into(),
            ));
        }
        let bin = a
            .bins
            .iter()
            .find_map(|b| self.env.which(b))
            .ok_or_else(|| {
                Error::InvalidArgument(format!("{} isn't installed on this computer", a.name))
            })?;
        let Some(signing_in) = SigningIn::start(a.id) else {
            return Ok(());
        };
        let program = cmd_shim_target(&bin).unwrap_or_else(|| bin.clone());
        if login.terminal {
            return self.sign_in_in_terminal(a.name, &program, login.args);
        }
        let mut cmd = std::process::Command::new(&program);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        // A GUI app has no shell PATH: an npm-installed CLI needs `node`
        // from the same dirs the agent was found in.
        if let Some(path) = self.env.path_var() {
            cmd.env("PATH", path);
        }
        let mut child = cmd
            .args(login.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| Error::io(&bin, e))?;
        // What it prints, kept (the last lines) so a failure can say why.
        let tail = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        for pipe in [
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let tail = tail.clone();
            std::thread::spawn(move || {
                use std::io::Read as _;
                let mut pipe = pipe;
                let mut buf = [0u8; 1024];
                while let Ok(n) = pipe.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
                    t.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if t.len() > 4096 {
                        let cut = t.len() - 4096;
                        let cut = (cut..t.len()).find(|i| t.is_char_boundary(*i)).unwrap_or(0);
                        t.drain(..cut);
                    }
                }
            });
        }
        // A login that is going to fail usually does so at once (no browser,
        // an old version, a refused flag): wait briefly so the person hears it.
        let early = std::time::Instant::now() + SIGN_IN_EARLY_WAIT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) if std::time::Instant::now() < early => {
                    std::thread::sleep(std::time::Duration::from_millis(25))
                }
                _ => break None,
            }
        };
        if let Some(s) = status {
            // Let the readers finish what the process printed.
            std::thread::sleep(std::time::Duration::from_millis(100));
            if !s.success() {
                let said = tail.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return Err(Error::InvalidArgument(signin::sign_in_failure(
                    a.name,
                    s.code(),
                    &said,
                )));
            }
            return Ok(());
        }
        // Reaped in the background: the sign-in waits for the browser.
        std::thread::spawn(move || {
            let _ = child.wait();
            drop(signing_in);
        });
        Ok(())
    }

    /// Runs `program args` in Terminal (macOS), where the agent asks its own
    /// questions.
    fn sign_in_in_terminal(&self, name: &str, program: &Path, args: &[&str]) -> Result<()> {
        if self.env.os != Os::MacOs {
            return Err(Error::InvalidArgument(format!(
                "{name} signs in by asking questions: open a terminal and run `{} {}`.",
                program
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("hermes"),
                args.join(" ")
            )));
        }
        let osascript = self
            .env
            .which("osascript")
            .unwrap_or_else(|| PathBuf::from("/usr/bin/osascript"));
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let line = std::iter::once(quote(&program.display().to_string()))
            .chain(args.iter().map(|a| quote(a)))
            .collect::<Vec<_>>()
            .join(" ");
        let script = format!(
            "tell application \"Terminal\"\nactivate\ndo script \"{}\"\nend tell",
            line.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let out = std::process::Command::new(&osascript)
            .args(["-e", &script])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| Error::io(&osascript, e))?;
        if out.status.success() {
            return Ok(());
        }
        Err(Error::InvalidArgument(signin::sign_in_failure(
            "Terminal",
            out.status.code(),
            &String::from_utf8_lossy(&out.stderr),
        )))
    }

    /// Alias of [`AgentSetup::detect`].
    pub fn status(&self) -> Vec<AgentStatus> {
        self.detect()
    }

    fn detect_one(&self, a: &AgentSpec, state: &State, bundled: &[Skill]) -> AgentStatus {
        let mut evidence = Vec::new();
        for b in a.bins {
            if let Some(p) = self.env.which(b) {
                evidence.push(format!("bin:{}", p.display()));
            }
        }
        for m in a.markers {
            let p = m.resolve(&self.env);
            if p.exists() && !self.only_cua_wrote(&p, a) {
                evidence.push(format!("path:{}", p.display()));
            }
        }
        if self.env.os == Os::MacOs {
            for app in a.apps {
                for d in &self.env.app_dirs {
                    let p = d.join(app);
                    if p.is_dir() {
                        evidence.push(format!("app:{}", p.display()));
                    }
                }
            }
        }
        let skills_dir = a.skills.map(|l| l.resolve(&self.env));
        let (mut skills_installed, mut skills_outdated) = (vec![], vec![]);
        if let Some(d) = &skills_dir {
            // Its own directory first, then the ones it also loads.
            let dirs: Vec<PathBuf> = std::iter::once(d.clone())
                .chain(a.also_reads.iter().map(|l| l.resolve(&self.env)))
                .collect();
            for s in bundled {
                let found = dirs.iter().find_map(|d| {
                    let p = d.join(&s.name);
                    fsutil::hash_dir(&p).map(|h| (p, h))
                });
                if let Some((p, h)) = found {
                    skills_installed.push(s.name.clone());
                    // Outdated only when cua wrote this copy and nobody has
                    // touched it since: that is the copy `update` refreshes.
                    // A copy the user installed another way (a newer
                    // cua-driver skill from its own installer) or edited is
                    // theirs, and setup skips it without `--force`, so it
                    // can never become current and must not hold the agent
                    // in "not set up".
                    let owned = state.skills.get(&p).is_some_and(|r| r.wrote(&h));
                    if h != s.hash && owned {
                        skills_outdated.push(s.name.clone());
                    }
                }
            }
        }
        let mut status = AgentStatus {
            id: a.id.into(),
            name: a.name.into(),
            installed: !evidence.is_empty(),
            evidence,
            skills_dir,
            mcp_config: None,
            mcp_format: None,
            cua_configured: false,
            cua_managed: false,
            cua_driver_configured: false,
            skills_installed,
            skills_outdated,
            error: None,
            unverified: (!a.unverified.is_empty()).then(|| a.unverified.to_string()),
            sign_in: a.login.map(|l| l.label.to_string()),
            signed_in: a.login.is_some_and(|l| {
                std::fs::metadata(l.file.resolve(&self.env))
                    .is_ok_and(|m| m.is_file() && m.len() > 0)
            }),
        };
        if let Some(m) = &a.mcp {
            let file = self.mcp_file(m);
            status.mcp_format = Some(m.format);
            // The channel's own entry (`cua`, or `cua-local`): Local never
            // reads Stable's as its own.
            let name = self.env.channel.mcp_server_name();
            match read_text(&file).and_then(|t| edit::get(m.format, &file, &t, m.key_path, name)) {
                Ok(Some(v)) => {
                    status.cua_configured = m
                        .shape
                        .command_of(&v)
                        .is_some_and(|(c, _)| is_cua_command(&c, self.env.channel));
                    status.cua_managed = state.record(name, &file).is_some_and(|r| r.value == v);
                }
                Ok(None) => {}
                Err(e) => status.error = Some(e.to_string()),
            }
            status.cua_driver_configured = read_text(&file)
                .and_then(|t| edit::get(m.format, &file, &t, m.key_path, DRIVER_MCP_SERVER_NAME))
                .is_ok_and(|v| v.is_some());
            status.mcp_config = Some(file);
        }
        status
    }

    /// Installs `skills` (bundled names; empty = all) into the skills
    /// directories of `agents`. Agents sharing a directory get one copy.
    /// A folder cua did not write, or one edited since, is skipped unless
    /// `force` (then the old folder is kept as a timestamped backup).
    pub fn install_skills(
        &self,
        agents: &[String],
        skill_names: &[String],
        force: bool,
    ) -> Result<Vec<Outcome>> {
        // Bad arguments are refused before anything is locked or created.
        self.specs(agents)?;
        let mut state = StateTx::begin(&self.state_path)?;
        self.install_skills_in(&mut state, agents, skill_names, force)
    }

    fn install_skills_in(
        &self,
        state: &mut StateTx,
        agents: &[String],
        skill_names: &[String],
        force: bool,
    ) -> Result<Vec<Outcome>> {
        let specs = self.specs(agents)?;
        let bundled = self.bundled_skills();
        let wanted: Vec<&Skill> = if skill_names.is_empty() {
            bundled.iter().collect()
        } else {
            skill_names
                .iter()
                .map(|n| {
                    // By the bundled name (`cua-spaces`) or the name this
                    // channel installs it under (`cua-spaces-local`).
                    bundled
                        .iter()
                        .find(|s| &s.name == n || &s.source == n)
                        .ok_or_else(|| Error::InvalidArgument(format!("unknown skill {n:?}")))
                })
                .collect::<Result<_>>()?
        };
        // Skills dir → agents. An agent that also loads another agent's
        // skills directory (Cursor, OpenCode and VS Code read
        // ~/.claude/skills) is served from there when that directory gets,
        // or already holds, cua's copies, so it does not list them twice.
        let primaries: BTreeSet<PathBuf> = specs
            .iter()
            .filter_map(|a| a.skills.map(|l| l.resolve(&self.env)))
            .collect();
        let holds_all = |dir: &Path| {
            wanted.iter().all(|s| {
                let dest = dir.join(&s.name);
                state.skills.get(&dest).is_some_and(|r| r.skill == s.name) && dest.is_dir()
            })
        };
        let mut dirs: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
        let mut out = Vec::new();
        for a in &specs {
            match a.skills {
                Some(l) => {
                    let own = l.resolve(&self.env);
                    let served_by = a
                        .also_reads
                        .iter()
                        .map(|l| l.resolve(&self.env))
                        .find(|d| *d != own && (primaries.contains(d) || holds_all(d)));
                    dirs.entry(served_by.unwrap_or(own))
                        .or_default()
                        .push(a.id.into())
                }
                None => out.push(Outcome {
                    agents: vec![a.id.into()],
                    target: Target::Skill,
                    item: String::new(),
                    path: PathBuf::new(),
                    change: Change::Skipped,
                    detail: format!("{} does not support Agent Skills", a.name),
                    backup: None,
                }),
            }
        }
        for (dir, ids) in dirs {
            for s in &wanted {
                let dest = dir.join(&s.name);
                out.push(self.install_one(state, s, &dest, &ids, force));
            }
        }
        state.save()?;
        Ok(out)
    }

    fn install_one(
        &self,
        state: &mut StateTx,
        s: &Skill,
        dest: &Path,
        ids: &[String],
        force: bool,
    ) -> Outcome {
        let mut o = Outcome {
            agents: ids.to_vec(),
            target: Target::Skill,
            item: s.name.clone(),
            path: dest.to_path_buf(),
            change: Change::Unchanged,
            detail: format!("{} {}", s.name, s.version),
            backup: None,
        };
        if let Err(e) = skills::recover(dest) {
            o.change = Change::Failed;
            o.detail = e.to_string();
            return o;
        }
        let current = fsutil::hash_dir(dest);
        let record = state.skills.get(dest).cloned();
        let owned_unmodified = match (&record, &current) {
            (Some(r), Some(h)) => r.wrote(h),
            _ => false,
        };
        let mut agents: BTreeSet<String> = record
            .as_ref()
            .map(|r| r.agents.clone())
            .unwrap_or_default();
        agents.extend(ids.iter().cloned());
        let mut written = SkillRecord {
            skill: s.name.clone(),
            version: s.version.clone(),
            hash: s.hash.clone(),
            agents,
            installed_at: state::now(),
            replacing: None,
        };
        if current.as_deref() == Some(s.hash.as_str()) {
            o.change = Change::Unchanged;
        } else if current.is_some() && !owned_unmodified && !force {
            o.change = Change::Skipped;
            o.detail = if record.is_some() {
                format!(
                    "{} was edited since cua installed it; use --force to replace",
                    dest.display()
                )
            } else {
                format!(
                    "{} exists and was not installed by cua; use --force to replace",
                    dest.display()
                )
            };
            return o;
        } else {
            // Forced over foreign or edited content: keep it.
            let bak = (current.is_some() && !owned_unmodified).then(|| {
                let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
                dest.with_file_name(format!("{}.cua-backup-{stamp}", s.name))
            });
            let existing = match (&bak, &current) {
                (Some(bak), _) => skills::Existing::KeepAs(bak),
                (None, Some(h)) => skills::Existing::Unedited(h),
                (None, None) => skills::Existing::Nothing,
            };
            // Recorded before the folder changes: if this run is killed after
            // that, the next one still knows the copy as cua's.
            written.replacing = current.clone().filter(|_| owned_unmodified);
            state.skills.insert(dest.to_path_buf(), written.clone());
            let result = state
                .save()
                .and_then(|()| skills::replace(self.env.channel, &s.source, dest, existing));
            if let Err(e) = result {
                match record {
                    Some(r) => state.skills.insert(dest.to_path_buf(), r),
                    None => state.skills.remove(dest),
                };
                o.change = Change::Failed;
                o.detail = e.to_string();
                return o;
            }
            written.replacing = None;
            o.backup = bak;
            o.change = if current.is_some() {
                Change::Updated
            } else {
                Change::Created
            };
        }
        state.skills.insert(dest.to_path_buf(), written);
        o
    }

    /// Configures `server` in the MCP config of each of `agents`.
    pub fn configure_mcp(&self, agents: &[String], server: &McpServer) -> Result<Vec<Outcome>> {
        self.write_mcp(&mut StateTx::begin(&self.state_path)?, agents, server, true)
    }

    /// [`Self::configure_mcp`] without its removal of the retired
    /// `cua-spaces` entry, so only `server` changes.
    pub fn configure_mcp_only(
        &self,
        agents: &[String],
        server: &McpServer,
    ) -> Result<Vec<Outcome>> {
        self.write_mcp(
            &mut StateTx::begin(&self.state_path)?,
            agents,
            server,
            false,
        )
    }

    fn write_mcp(
        &self,
        state: &mut StateTx,
        agents: &[String],
        server: &McpServer,
        drop_legacy: bool,
    ) -> Result<Vec<Outcome>> {
        if server.name.trim().is_empty() || server.command.trim().is_empty() {
            return Err(Error::InvalidArgument(
                "the MCP server needs a name and a command".into(),
            ));
        }
        let specs = self.specs(agents)?;
        let mut out = Vec::new();
        for a in specs {
            let Some(m) = &a.mcp else {
                out.push(Outcome {
                    agents: vec![a.id.into()],
                    target: Target::Mcp,
                    item: server.name.clone(),
                    path: PathBuf::new(),
                    change: Change::Skipped,
                    detail: format!("{} does not support MCP servers", a.name),
                    backup: None,
                });
                continue;
            };
            let file = self.mcp_file(m);
            let mut o = Outcome {
                agents: vec![a.id.into()],
                target: Target::Mcp,
                item: server.name.clone(),
                path: file.clone(),
                change: Change::Unchanged,
                detail: String::new(),
                backup: None,
            };
            if let Err(e) = self.configure_one(state, a, m, &file, server, &mut o) {
                o.change = Change::Failed;
                o.detail = e.to_string();
            } else if server.name == self.env.channel.mcp_server_name() {
                self.record_connected(state, a.id);
            }
            out.push(o);
            // The old entry is the released app's to clean up. Local never
            // wrote it, and removing it would break a Stable setup that
            // still has it.
            if drop_legacy
                && server.name != LEGACY_SPACES_MCP_NAME
                && self.env.channel == CuaChannel::Stable
            {
                out.extend(self.drop_legacy_spaces_mcp(state, a, m, &file));
            }
            // Each agent as it is done: a run stopped halfway still knows
            // what it wrote, and what was there before.
            state.save()?;
        }
        connection::invalidate();
        Ok(out)
    }

    /// Removes a stale `cua-spaces` entry that still launches the retired
    /// Python `spaces_mcp.py` (its tools now come from the cua server). Any
    /// other `cua-spaces` entry is left alone.
    fn drop_legacy_spaces_mcp(
        &self,
        state: &mut State,
        a: &AgentSpec,
        m: &McpSpec,
        file: &Path,
    ) -> Option<Outcome> {
        let mut o = Outcome {
            agents: vec![a.id.into()],
            target: Target::Mcp,
            item: LEGACY_SPACES_MCP_NAME.into(),
            path: file.to_path_buf(),
            change: Change::Removed,
            detail: "retired Spaces Python MCP (spaces_mcp.py)".into(),
            backup: None,
        };
        // Whether there was such an entry.
        let result = on_fresh_config(state, file, &mut o, |state, o| {
            let Ok(seen) = read_config(file) else {
                return Ok(false);
            };
            let text = seen.as_deref().unwrap_or_default();
            let retired = edit::get(m.format, file, text, m.key_path, LEGACY_SPACES_MCP_NAME)
                .ok()
                .flatten()
                .is_some_and(|e| e.to_string().contains("spaces_mcp.py"));
            if !retired {
                return Ok(false);
            }
            o.backup = state.ensure_backup(file)?;
            let via_cli = m
                .owner_cli
                .filter(|_| self.env.run_agent_clis)
                .and_then(|c| self.env.which(c.bin()).map(|bin| (c, bin)))
                .map(|(c, bin)| (c, cmd_shim_target(&bin).unwrap_or(bin)));
            if let Some((cli, bin)) = via_cli {
                fsutil::ensure_unchanged(file, seen.as_deref().map(str::as_bytes))?;
                run_cli(&self.env, &bin, &cli.remove_args(LEGACY_SPACES_MCP_NAME))?;
            } else if let Some(new) =
                edit::remove(m.format, file, text, m.key_path, LEGACY_SPACES_MCP_NAME)?
            {
                fsutil::replace(file, seen.as_deref().map(str::as_bytes), new.as_bytes())?;
            }
            Ok(true)
        });
        match result {
            Ok(true) => {}
            Ok(false) => return None,
            Err(e) => {
                o.change = Change::Failed;
                o.detail = e.to_string();
            }
        }
        Some(o)
    }

    fn configure_one(
        &self,
        state: &mut State,
        a: &AgentSpec,
        m: &McpSpec,
        file: &Path,
        server: &McpServer,
        o: &mut Outcome,
    ) -> Result<()> {
        on_fresh_config(state, file, o, |state, o| {
            self.try_configure_one(state, a, m, file, server, o)
        })
    }

    fn try_configure_one(
        &self,
        state: &mut State,
        a: &AgentSpec,
        m: &McpSpec,
        file: &Path,
        server: &McpServer,
        o: &mut Outcome,
    ) -> Result<()> {
        let seen = read_config(file)?;
        let text = seen.as_deref().unwrap_or_default();
        edit::validate(m.format, file, text)?;
        let fields = m.shape.fields(server);
        let want = edit::to_value(&fields);
        let existing = edit::get(m.format, file, text, m.key_path, &server.name)?;
        let record = state.record(&server.name, file).cloned();
        let remember = |state: &mut State, previous: Option<Value>| {
            let mut agents = record
                .as_ref()
                .map(|r| r.agents.clone())
                .unwrap_or_default();
            agents.insert(a.id.to_string());
            state.records_mut(&server.name).insert(
                file.to_path_buf(),
                McpRecord {
                    agents,
                    format: m.format,
                    key_path: m.key_path.iter().map(|s| s.to_string()).collect(),
                    name: server.name.clone(),
                    value: want.clone(),
                    previous,
                    written_at: state::now(),
                },
            );
        };
        // The user's own entry that cua replaces (restored on remove): what
        // is there now when cua did not write it, unless it is itself a cua
        // registration. Else the one cua replaced before.
        let foreign = existing
            .as_ref()
            .filter(|v| **v != want && record.as_ref().is_none_or(|r| **v != r.value));
        let previous = foreign
            .filter(|v| {
                !m.shape
                    .command_of(v)
                    .is_some_and(|(c, _)| is_cua_command(&c, self.env.channel))
            })
            .cloned()
            .or_else(|| record.as_ref().and_then(|r| r.previous.clone()));
        if existing.as_ref() == Some(&want) {
            o.change = Change::Unchanged;
            o.detail = "already configured".into();
            remember(state, previous);
            return Ok(());
        }
        let via_cli = m
            .owner_cli
            .filter(|_| self.env.run_agent_clis)
            .and_then(|c| self.env.which(c.bin()).map(|bin| (c, bin)));
        // The edit is computed first, so a file it refuses is not backed up.
        let edited = match via_cli {
            Some(_) => None,
            None => Some(edit::upsert(
                m.format,
                file,
                text,
                m.key_path,
                &server.name,
                &fields,
            )?),
        };
        if foreign.is_some() {
            // The recorded backup was taken before the user wrote this entry,
            // so it does not hold it. (It stays on disk.)
            state.backups.remove(file);
        }
        o.backup = state.ensure_backup(file)?;
        if let Some((cli, bin)) = via_cli {
            fsutil::ensure_unchanged(file, seen.as_deref().map(str::as_bytes))?;
            let write = || -> Result<()> {
                if existing.is_some() {
                    run_cli(&self.env, &bin, &cli.remove_args(&server.name))?;
                }
                run_cli(
                    &self.env,
                    &bin,
                    &cli.add_args(&server.name, &edit::fields_json(&fields)),
                )?;
                let back = edit::get(m.format, file, &read_text(file)?, m.key_path, &server.name)?;
                if back.as_ref() != Some(&want) {
                    return Err(Error::Internal(format!(
                        "`{} mcp add-json` succeeded but {} does not hold the expected entry",
                        cli.bin(),
                        file.display()
                    )));
                }
                Ok(())
            };
            if let Err(e) = write() {
                // Two commands, not one edit: a failure in between has
                // already removed the entry that was there.
                return Err(match put_back(m, file, &server.name, existing.as_ref()) {
                    Ok(()) => e,
                    Err(undo) => Error::Internal(format!(
                        "{e}; the {:?} entry that was there could not be put back ({undo}){}",
                        server.name,
                        state
                            .backups
                            .get(file)
                            .map(|b| format!(", it is in {}", b.display()))
                            .unwrap_or_default()
                    )),
                });
            }
            o.detail = format!("via `{} mcp add-json`", cli.bin());
        } else if let Some(new) = edited {
            fsutil::replace(file, seen.as_deref().map(str::as_bytes), new.as_bytes())?;
        }
        o.change = if existing.is_some() {
            Change::Updated
        } else {
            Change::Created
        };
        if o.detail.is_empty() {
            o.detail = format!("{} {}", server.command, server.args.join(" "));
        }
        remember(state, previous);
        Ok(())
    }

    /// Undoes what cua wrote for `agents`, for Cua Spaces only: MCP entries
    /// that still hold the exact value cua wrote (the entry that was there
    /// before, if any, is restored), and skill folders cua installed and
    /// nobody edited (a folder shared with an agent not being removed stays).
    /// Cua Driver's entries (`cua-driver`) stay; see
    /// [`AgentSetup::remove_with`] to remove them too.
    pub fn remove(&self, agents: &[String], parts: Parts) -> Result<Vec<Outcome>> {
        self.remove_with(agents, parts, RemoveOptions::default())
    }

    /// [`AgentSetup::remove`] with options: `include_cua_driver` removes the
    /// `cua-driver` server and skill too (otherwise each gets a `Skipped` row
    /// that says it was kept), and `dry_run` writes nothing and returns the
    /// rows a real run would produce, so a preview lists exactly what the
    /// run removes.
    pub fn remove_with(
        &self,
        agents: &[String],
        parts: Parts,
        opts: RemoveOptions,
    ) -> Result<Vec<Outcome>> {
        let specs = self.specs(agents)?;
        let mut state = if opts.dry_run {
            StateTx::preview(&self.state_path)?
        } else {
            StateTx::begin(&self.state_path)?
        };
        let mut out = Vec::new();
        if parts.mcp {
            for a in &specs {
                state.connections.remove(a.id);
                let Some(m) = &a.mcp else { continue };
                let file = self.mcp_file(m);
                // The channel's server (`cua`, or `cua-local`) always gets a
                // row; other servers (`cua-driver`) only when cua registered
                // them there, and never for Local (below).
                let mut names = state.names_in(&file);
                let own = self.env.channel.mcp_server_name();
                if state.record(own, &file).is_none() {
                    names.insert(0, own.to_string());
                }
                for name in names {
                    // Local removes its own server and no other: `cua` is the
                    // released app's and `cua-driver` is Cua Driver's, names
                    // Local does not own even when its record says it wrote
                    // the entry first (CUA-1776).
                    if self.env.channel.is_local() && name != own {
                        continue;
                    }
                    let mut o = Outcome {
                        agents: vec![a.id.into()],
                        target: Target::Mcp,
                        item: name.clone(),
                        path: file.clone(),
                        change: Change::Skipped,
                        detail: String::new(),
                        backup: None,
                    };
                    if is_cua_driver_name(&name) && !opts.include_cua_driver {
                        o.detail = KEPT_CUA_DRIVER.into();
                        out.push(o);
                        continue;
                    }
                    if let Err(e) = self.remove_mcp(&mut state, a, m, &name, opts.dry_run, &mut o) {
                        o.change = Change::Failed;
                        o.detail = e.to_string();
                    }
                    out.push(o);
                }
            }
        }
        if parts.skills {
            let ids: BTreeSet<String> = specs.iter().map(|a| a.id.to_string()).collect();
            // Their own directories and the ones they are served from.
            let dirs: BTreeSet<PathBuf> = specs
                .iter()
                .flat_map(|a| a.skills.iter().chain(a.also_reads))
                .map(|l| l.resolve(&self.env))
                .collect();
            let owned: Vec<PathBuf> = state
                .skills
                .keys()
                .filter(|p| p.parent().is_some_and(|d| dirs.contains(d)))
                .cloned()
                .collect();
            for dest in owned {
                let mut r = state.skills[&dest].clone();
                let removing: Vec<String> = r.agents.intersection(&ids).cloned().collect();
                if removing.is_empty() {
                    continue;
                }
                let mut o = Outcome {
                    agents: removing,
                    target: Target::Skill,
                    item: r.skill.clone(),
                    path: dest.clone(),
                    change: Change::Skipped,
                    detail: String::new(),
                    backup: None,
                };
                if is_cua_driver_name(&r.skill) && !opts.include_cua_driver {
                    o.detail = KEPT_CUA_DRIVER.into();
                    out.push(o);
                    continue;
                }
                r.agents.retain(|x| !ids.contains(x));
                if !r.agents.is_empty() {
                    o.detail = format!(
                        "kept for {}",
                        r.agents.iter().cloned().collect::<Vec<_>>().join(", ")
                    );
                    state.skills.insert(dest.clone(), r);
                } else {
                    let recovered = if opts.dry_run {
                        Ok(())
                    } else {
                        skills::recover(&dest)
                    };
                    if let Err(e) = recovered {
                        o.change = Change::Failed;
                        o.detail = e.to_string();
                        out.push(o);
                        continue;
                    }
                    let gone = match fsutil::hash_dir(&dest) {
                        None => {
                            o.detail = "already gone".into();
                            Ok(())
                        }
                        Some(h) if !r.wrote(&h) => Err(fsutil::changed(&dest)),
                        Some(_) if opts.dry_run => Ok(()),
                        Some(h) => skills::remove(&dest, &h),
                    };
                    match gone {
                        Ok(()) => {
                            o.change = Change::Removed;
                            state.skills.remove(&dest);
                        }
                        Err(e) if !fsutil::is_changed(&e) => {
                            o.change = Change::Failed;
                            o.detail = e.to_string();
                        }
                        Err(_) => {
                            o.detail = "edited since cua installed it; left in place".into();
                            state.skills.remove(&dest);
                        }
                    }
                }
                out.push(o);
            }
        }
        state.save()?;
        Ok(out)
    }

    fn remove_mcp(
        &self,
        state: &mut State,
        a: &AgentSpec,
        m: &McpSpec,
        name: &str,
        dry_run: bool,
        o: &mut Outcome,
    ) -> Result<()> {
        let file = self.mcp_file(m);
        on_fresh_config(state, &file, o, |state, o| {
            self.try_remove_mcp(state, a, m, &file, name, dry_run, o)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn try_remove_mcp(
        &self,
        state: &mut State,
        a: &AgentSpec,
        m: &McpSpec,
        file: &Path,
        name: &str,
        dry_run: bool,
        o: &mut Outcome,
    ) -> Result<()> {
        // `cua`'s record may carry another name (older states).
        let key = if state.mcp.get(file).is_some_and(|r| r.name == name) {
            MCP_SERVER_NAME
        } else {
            name
        };
        let Some(mut r) = state.record(key, file).cloned() else {
            o.detail = "not configured by cua".into();
            return Ok(());
        };
        let seen = read_config(file)?;
        let text = seen.as_deref().unwrap_or_default();
        let current = edit::get(m.format, file, text, m.key_path, &r.name)?;
        o.item = r.name.clone();
        if current.as_ref() != Some(&r.value) {
            o.detail = if current.is_none() {
                "already removed".into()
            } else {
                "the entry changed since cua wrote it; left in place".into()
            };
            state.forget(key, file);
            return Ok(());
        }
        let via_cli = m
            .owner_cli
            .filter(|_| self.env.run_agent_clis)
            .and_then(|c| self.env.which(c.bin()).map(|bin| (c, bin)));
        // A file cua created has no recorded backup and needs none here.
        let had_backup = state.backups.contains_key(file);
        if let (Some((cli, bin)), None) = (via_cli, &r.previous) {
            if !dry_run {
                if had_backup {
                    o.backup = state.ensure_backup(file)?;
                }
                fsutil::ensure_unchanged(file, seen.as_deref().map(str::as_bytes))?;
                run_cli(&self.env, &bin, &cli.remove_args(&r.name))?;
            }
        } else {
            // The edit is worked out on a dry run too: one the format cannot
            // make without losing comments fails here, as it does for real.
            let new = match &r.previous {
                Some(prev) => Some(edit::restore(
                    m.format, file, text, m.key_path, &r.name, prev,
                )?),
                None => edit::remove(m.format, file, text, m.key_path, &r.name)?,
            };
            if let (Some(new), false) = (new, dry_run) {
                if had_backup {
                    o.backup = state.ensure_backup(file)?;
                }
                fsutil::replace(file, seen.as_deref().map(str::as_bytes), new.as_bytes())?;
            }
        }
        o.change = Change::Removed;
        o.detail = if r.previous.is_some() {
            "restored the previous entry".into()
        } else {
            "removed".into()
        };
        r.agents.remove(a.id);
        state.forget(key, file);
        Ok(())
    }

    /// Background computer-use for `agents`: the bundled `cua-driver` skill
    /// and the `cua-driver` MCP server (`server`, usually
    /// [`McpServer::driver_for`]). `parts` picks either or both. Agents
    /// without MCP support get the skill only. The same step backs
    /// `cua agents setup --cua-driver`, the installers' `cua-driver` item and
    /// the Spaces onboarding card.
    pub fn setup_cua_driver(
        &self,
        agents: &[String],
        server: &McpServer,
        parts: Parts,
        force: bool,
    ) -> Result<Vec<Outcome>> {
        if server.name != DRIVER_MCP_SERVER_NAME {
            return Err(Error::InvalidArgument(format!(
                "the cua-driver server must be named {DRIVER_MCP_SERVER_NAME:?}"
            )));
        }
        let mut out = Vec::new();
        if parts.skills {
            out.extend(self.install_skills(agents, &[DRIVER_SKILL.to_string()], force)?);
        }
        if parts.mcp {
            // Only a cua-driver that runs and answers MCP is written, by
            // absolute path: a bare or missing command would leave every
            // agent with a server that fails to start (ENOENT).
            let checked = driver::resolve(&self.env, &server.command)
                .ok_or_else(|| "cua-driver isn't installed".to_string())
                .and_then(|p| driver::check(&p).map(|_| p));
            match checked {
                Ok(path) => {
                    let server = McpServer {
                        command: path.display().to_string(),
                        ..server.clone()
                    };
                    let with_mcp: Vec<String> = self
                        .specs(agents)?
                        .iter()
                        .filter(|a| a.mcp.is_some())
                        .map(|a| a.id.to_string())
                        .collect();
                    out.extend(self.configure_mcp(&with_mcp, &server)?);
                }
                Err(why) => out.extend(self.driver_unavailable(agents, &why)?),
            }
        }
        Ok(out)
    }

    /// One failed `cua-driver` MCP row per agent in `agents` that supports
    /// MCP, saying `why`; no config is touched.
    pub fn driver_unavailable(&self, agents: &[String], why: &str) -> Result<Vec<Outcome>> {
        Ok(self
            .specs(agents)?
            .iter()
            .filter_map(|a| {
                let m = a.mcp.as_ref()?;
                Some(Outcome {
                    agents: vec![a.id.into()],
                    target: Target::Mcp,
                    item: DRIVER_MCP_SERVER_NAME.into(),
                    path: self.mcp_file(m),
                    change: Change::Failed,
                    detail: why.to_string(),
                    backup: None,
                })
            })
            .collect())
    }

    /// Refreshes every skill folder cua installed to this build's content
    /// (edited folders are skipped), and re-points every MCP entry cua
    /// manages that still holds its recorded value to `server`.
    pub fn update(&self, server: Option<&McpServer>) -> Result<Vec<Outcome>> {
        // One lock from the plan to the last write: what another run removes
        // meanwhile must not come back.
        let mut state = StateTx::begin(&self.state_path)?;
        let mut out = Vec::new();
        let mut by_dir: BTreeMap<PathBuf, (Vec<String>, Vec<String>)> = BTreeMap::new();
        for (dest, r) in &state.skills {
            if let Some(dir) = dest.parent() {
                let e = by_dir.entry(dir.to_path_buf()).or_default();
                e.0.extend(r.agents.iter().cloned());
                e.1.push(r.skill.clone());
            }
        }
        for (_dir, (agents, names)) in by_dir {
            let mut agents = agents;
            agents.sort();
            agents.dedup();
            let known: Vec<String> = agents
                .into_iter()
                .filter(|a| registry::find(a).is_some())
                .collect();
            let bundled = self.bundled_skills();
            let names: Vec<String> = names
                .into_iter()
                .filter(|n| bundled.iter().any(|s| &s.name == n))
                .collect();
            if known.is_empty() || names.is_empty() {
                continue;
            }
            out.extend(self.install_skills_in(&mut state, &known, &names, false)?);
        }
        if let Some(server) = server {
            let agents: Vec<String> = state
                .records(&server.name)
                .into_iter()
                .flat_map(|r| r.values())
                .flat_map(|r| r.agents.iter().cloned())
                .filter(|a| registry::find(a).is_some())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            for a in agents {
                let spec = registry::find(&a).expect("filtered");
                let Some(m) = &spec.mcp else { continue };
                let file = self.mcp_file(m);
                let text = read_text(&file).unwrap_or_default();
                let current = edit::get(m.format, &file, &text, m.key_path, &server.name)
                    .ok()
                    .flatten();
                let recorded = state.record(&server.name, &file).map(|r| r.value.clone());
                if current.is_some() && current == recorded {
                    out.extend(self.write_mcp(&mut state, &[a], server, true)?);
                }
            }
        }
        Ok(out)
    }
}

/// The text of config `file`, `None` when it does not exist.
fn read_config(file: &Path) -> Result<Option<String>> {
    fsutil::read_existing(file)?
        .map(|b| {
            String::from_utf8(b).map_err(|_| Error::Malformed {
                path: file.to_path_buf(),
                detail: "not UTF-8 text".into(),
            })
        })
        .transpose()
}

/// [`read_config`], with a missing file as an empty one.
fn read_text(file: &Path) -> Result<String> {
    Ok(read_config(file)?.unwrap_or_default())
}

/// Runs `edit`, which reads config `file`, backs it up and replaces it, again
/// from the start when the user or the agent saved the file in between
/// ([`fsutil::retry_changed`]). The backup that attempt took goes with it: it
/// is not of the version cua ends up replacing.
fn on_fresh_config<T>(
    state: &mut State,
    file: &Path,
    o: &mut Outcome,
    mut edit: impl FnMut(&mut State, &mut Outcome) -> Result<T>,
) -> Result<T> {
    let recorded = state.backups.get(file).cloned();
    fsutil::retry_changed(|| {
        let r = edit(state, o);
        if r.as_ref().is_err_and(fsutil::is_changed) {
            if let Some(b) = o.backup.take() {
                let _ = std::fs::remove_file(b);
            }
            match &recorded {
                Some(b) => state.backups.insert(file.to_path_buf(), b.clone()),
                None => state.backups.remove(file),
            };
        }
        r
    })
}

/// The program an npm `.cmd` shim runs, when it is a native executable
/// next to the shim (`"%dp0%\node_modules\...\claude.exe" %*`, as the
/// Claude Code npm package installs).
///
/// Windows runs a `.cmd` through cmd.exe, so Rust escapes each `"` of an
/// argument as `""`; Claude Code's native `claude.exe` does not read that
/// back, and `claude mcp add-json` got mangled JSON ("Invalid configuration:
/// : Invalid input", CUA-1703). Running the executable directly uses the
/// normal `\"` escaping, which it parses.
fn cmd_shim_target(shim: &Path) -> Option<PathBuf> {
    let ext = shim.extension()?.to_str()?.to_ascii_lowercase();
    if ext != "cmd" && ext != "bat" {
        return None;
    }
    let text = std::fs::read_to_string(shim).ok()?;
    let dir = shim.parent()?;
    text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix('"')?;
        let rest = rest
            .strip_prefix("%dp0%\\")
            .or_else(|| rest.strip_prefix("%~dp0\\"))
            .or_else(|| rest.strip_prefix("%~dp0"))?;
        let (rel, tail) = rest.split_once('"')?;
        if tail.trim() != "%*" || !rel.to_ascii_lowercase().ends_with(".exe") {
            return None;
        }
        let exe = rel
            .split('\\')
            .filter(|p| !p.is_empty())
            .fold(dir.to_path_buf(), |p, c| p.join(c));
        exe.is_file().then_some(exe)
    })
}

/// An agent whose sign-in is running, so that it is not started twice. Only
/// this list is locked meanwhile: other agents can sign in too.
struct SigningIn(&'static str);

static SIGNING_IN: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

impl SigningIn {
    /// None when `agent` is signing in already.
    fn start(agent: &'static str) -> Option<Self> {
        let mut running = SIGNING_IN.lock().unwrap_or_else(|e| e.into_inner());
        if running.contains(&agent) {
            return None;
        }
        running.push(agent);
        Some(Self(agent))
    }
}

impl Drop for SigningIn {
    fn drop(&mut self) {
        SIGNING_IN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|a| *a != self.0);
    }
}

/// Makes `name` in config `file` hold `entry` again (`None`: no entry).
fn put_back(m: &McpSpec, file: &Path, name: &str, entry: Option<&Value>) -> Result<()> {
    fsutil::retry_changed(|| {
        let seen = read_config(file)?;
        let text = seen.as_deref().unwrap_or_default();
        if edit::get(m.format, file, text, m.key_path, name)?.as_ref() == entry {
            return Ok(());
        }
        let new = match entry {
            Some(entry) => Some(edit::restore(
                m.format, file, text, m.key_path, name, entry,
            )?),
            None => edit::remove(m.format, file, text, m.key_path, name)?,
        };
        match new {
            Some(new) => fsutil::replace(file, seen.as_deref().map(str::as_bytes), new.as_bytes()),
            None => Ok(()),
        }
    })
    // Not a change the caller may answer by starting over.
    .map_err(|e| Error::Internal(e.to_string()))
}

/// How long an agent's own command may take to change its config. It runs
/// while the setup's lock is held, so a stuck one must not hold up every
/// later run.
const OWNER_CLI_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// Runs an agent's own command in `env`: a GUI app has no shell PATH, and
/// an npm-installed command is a script that needs `node` from it.
fn run_cli(env: &HostEnv, bin: &Path, args: &[String]) -> Result<()> {
    run_cli_within(env, bin, args, OWNER_CLI_TIMEOUT)
}

fn run_cli_within(
    env: &HostEnv,
    bin: &Path,
    args: &[String],
    timeout: std::time::Duration,
) -> Result<()> {
    let program = cmd_shim_target(bin).unwrap_or_else(|| bin.to_path_buf());
    let mut cmd = connection::base_command(env, &program);
    cmd.args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let (status, _, stderr) =
        connection::run_bounded(&mut cmd, timeout).map_err(|e| Error::io(bin, e))?;
    if status.success() {
        Ok(())
    } else {
        let err: String = String::from_utf8_lossy(&stderr)
            .trim()
            .chars()
            .take(300)
            .collect();
        Err(Error::Internal(format!(
            "`{} {}` failed: {err}",
            bin.display(),
            args.first().map(String::as_str).unwrap_or_default()
        )))
    }
}

#[cfg(test)]
mod cmd_shim_tests {
    use super::{HostEnv, cmd_shim_target};

    /// What `npm i -g @anthropic-ai/claude-code` writes (cmd-shim).
    const NATIVE_SHIM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\"   %*\r\n";
    /// A shim that runs a script through node.
    const NODE_SHIM: &str = "@ECHO off\r\nSETLOCAL\r\nCALL :find_dp0\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n)\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\x\\cli.js\" %*\r\n";

    fn npm_dir(shim: &str, exe: bool) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("claude.cmd"), shim).unwrap();
        if exe {
            let bin = d.path().join("node_modules/@anthropic-ai/claude-code/bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("claude.exe"), b"MZ").unwrap();
        }
        d
    }

    #[test]
    fn the_current_env_also_searches_the_usual_install_dirs() {
        let env = HostEnv::current();
        for dir in env.well_known_bin_dirs() {
            assert!(env.path.contains(&dir), "{}", dir.display());
        }
    }

    #[test]
    fn an_npm_shim_resolves_to_the_native_claude() {
        let d = npm_dir(NATIVE_SHIM, true);
        let exe = cmd_shim_target(&d.path().join("claude.cmd")).unwrap();
        assert!(exe.ends_with("node_modules/@anthropic-ai/claude-code/bin/claude.exe"));
        assert!(exe.is_file());
    }

    #[test]
    fn other_shims_and_programs_are_left_alone() {
        // The executable the shim names is missing.
        let d = npm_dir(NATIVE_SHIM, false);
        assert_eq!(cmd_shim_target(&d.path().join("claude.cmd")), None);
        // A node script, not an executable.
        let d = npm_dir(NODE_SHIM, false);
        assert_eq!(cmd_shim_target(&d.path().join("claude.cmd")), None);
        // Not a batch file.
        let d = npm_dir(NATIVE_SHIM, true);
        std::fs::write(d.path().join("claude.exe"), b"MZ").unwrap();
        assert_eq!(cmd_shim_target(&d.path().join("claude.exe")), None);
    }
}

#[cfg(test)]
mod concurrent_edit_tests {
    use super::*;
    use fsutil::steps;

    fn setup() -> (tempfile::TempDir, AgentSetup, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let setup = AgentSetup::new(HostEnv::isolated(d.path()));
        let file = join_rel(d.path(), ".cursor/mcp.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{\"mcpServers\": {}}").unwrap();
        (d, setup, file)
    }

    /// Saves `texts` to `file`, one each time cua is about to replace it.
    fn user_saves(
        file: &Path,
        texts: Vec<String>,
    ) -> impl FnMut(&str) -> std::io::Result<()> + 'static {
        let (file, mut texts) = (file.to_path_buf(), texts.into_iter());
        move |step| match (step == "check").then(|| texts.next()).flatten() {
            Some(t) => std::fs::write(&file, t),
            None => Ok(()),
        }
    }

    fn backups(file: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p != file)
            .collect()
    }

    #[test]
    fn a_config_saved_during_an_edit_keeps_both_changes() {
        let (_d, setup, file) = setup();
        let agents = ["cursor".to_string()];
        let server = McpServer::new("/x/cua");
        let theirs = r#"{"mcpServers": {"mine": {"command": "m"}}}"#;
        let out = steps::with(user_saves(&file, vec![theirs.into()]), || {
            setup.configure_mcp(&agents, &server).unwrap()
        });
        assert_eq!(out[0].change, Change::Created, "{out:?}");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.contains("\"mine\"") && text.contains("\"cua\""),
            "{text}"
        );
        // One backup, of the version cua replaced.
        let b = backups(&file);
        assert_eq!(b, [out[0].backup.clone().unwrap()]);
        assert_eq!(std::fs::read_to_string(&b[0]).unwrap(), theirs);

        let later = text.replace("\"mine\"", "\"renamed\"");
        let out = steps::with(user_saves(&file, vec![later]), || {
            setup.remove(&agents, Parts::ALL).unwrap()
        });
        assert_eq!(out[0].change, Change::Removed, "{out:?}");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.contains("\"renamed\"") && !text.contains("\"cua\""),
            "{text}"
        );
    }

    #[test]
    fn a_config_that_never_holds_still_is_left_to_its_writer() {
        let (_d, setup, file) = setup();
        let texts = (0..100).map(|n| format!("{{\"n\": {n}}}")).collect();
        let out = steps::with(user_saves(&file, texts), || {
            setup
                .configure_mcp(&["cursor".to_string()], &McpServer::new("/x/cua"))
                .unwrap()
        });
        assert_eq!(out[0].change, Change::Failed);
        assert!(out[0].detail.contains("changed while cua"), "{out:?}");
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .starts_with("{\"n\":")
        );
        assert!(backups(&file).is_empty());
        let state = State::load(setup.state_path()).unwrap();
        assert!(state.mcp.is_empty() && state.backups.is_empty());
    }

    #[test]
    fn a_failed_or_killed_skill_update_does_not_stop_the_next_one() {
        let (_d, setup, _) = setup();
        let agents = ["claude-code".to_string()];
        let names = ["cua-spaces".to_string()];
        let install = || setup.install_skills(&agents, &names, false).unwrap();
        let first = install();
        let dest = first[0].path.clone();
        // As if an older cua had installed it.
        let md = dest.join("SKILL.md");
        let older = |hash_of: &dyn Fn(String) -> (String, Option<String>)| {
            std::fs::write(&md, "older").unwrap();
            let (hash, replacing) = hash_of(fsutil::hash_dir(&dest).unwrap());
            let mut tx = StateTx::begin(setup.state_path()).unwrap();
            let r = tx.skills.get_mut(&dest).unwrap();
            r.hash = hash;
            r.replacing = replacing;
            tx.save().unwrap();
        };
        older(&|h| (h, None));
        let out = steps::with(
            |s| match s {
                "skill place" => Err(std::io::Error::other("disk full")),
                _ => Ok(()),
            },
            || setup.update(None).unwrap(),
        );
        assert_eq!(out[0].change, Change::Failed, "{out:?}");
        assert_eq!(std::fs::read_to_string(&md).unwrap(), "older");
        assert_eq!(setup.update(None).unwrap()[0].change, Change::Updated);

        // Killed after recording the update, with the folder still the older
        // copy, and then a newer cua runs.
        older(&|h| ("a version between".into(), Some(h)));
        assert_eq!(install()[0].change, Change::Updated);
        // Killed right after the swap.
        older(&|h| (h, Some("the one before".into())));
        assert_eq!(install()[0].change, Change::Updated);
        let state = State::load(setup.state_path()).unwrap();
        assert_eq!(state.skills[&dest].replacing, None);
        // An edit is still an edit.
        std::fs::write(&md, "mine").unwrap();
        assert_eq!(install()[0].change, Change::Skipped);
    }
}

/// An agent whose config is written by its own command (Claude Code).
#[cfg(all(test, unix))]
mod owner_cli_tests {
    use super::*;
    use std::time::{Duration, Instant};

    const THEIRS: &str = r#"{"mcpServers": {"cua": {"command": "/mine", "args": ["x"]}}}"#;

    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let tmp = path.with_extension("new");
        std::fs::write(&tmp, body).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&tmp, path).unwrap();
    }

    /// A home whose `claude` is `body`, and the config it writes.
    fn setup(body: impl FnOnce(&Path) -> String) -> (tempfile::TempDir, AgentSetup, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let file = d.path().join(".claude.json");
        script(&bin.join("claude"), &body(&file));
        let mut env = HostEnv::isolated(d.path());
        env.run_agent_clis = true;
        env.path = vec![bin, "/usr/bin".into(), "/bin".into()];
        (d, AgentSetup::new(env), file)
    }

    fn configure(setup: &AgentSetup) -> Outcome {
        setup
            .configure_mcp(&["claude-code".into()], &McpServer::new("/x/cua"))
            .unwrap()
            .remove(0)
    }

    /// `add-json` writes its last argument as the `cua` entry.
    fn add(file: &Path) -> String {
        format!(
            "for json; do :; done\nprintf '{{\"mcpServers\": {{\"cua\": %s}}}}' \"$json\" > '{}'\n",
            file.display()
        )
    }

    #[test]
    fn a_failed_add_puts_the_entry_it_removed_back() {
        let (_d, setup, file) = setup(|file| {
            format!(
                "#!/bin/sh\ncase \"$*\" in *add-json*) echo no >&2; exit 1 ;; esac\n\
                 printf '{{\"mcpServers\": {{}}, \"n\": 1}}' > '{}'\n",
                file.display()
            )
        });
        std::fs::write(&file, THEIRS).unwrap();
        let o = configure(&setup);
        assert_eq!(o.change, Change::Failed, "{o:?}");
        let now: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let was: Value = serde_json::from_str(THEIRS).unwrap();
        assert_eq!(now["mcpServers"], was["mcpServers"]);
        assert_eq!(now["n"], 1, "what the command saved besides it stays");
    }

    #[test]
    fn an_npm_installed_command_finds_its_interpreter() {
        let (d, setup, _file) = setup(|_| "#!/usr/bin/env cua-test-node\n".into());
        script(
            &d.path().join("bin/cua-test-node"),
            &format!("#!/bin/sh\n{}", add(&d.path().join(".claude.json"))),
        );
        let o = configure(&setup);
        assert_eq!(o.change, Change::Created, "{o:?}");
    }

    #[test]
    fn a_process_the_command_leaves_behind_does_not_hold_up_the_setup() {
        let (_d, setup, _file) =
            setup(|file| format!("#!/bin/sh\n{}sleep 12 &\nexit 0\n", add(file)));
        let start = Instant::now();
        let o = configure(&setup);
        assert_eq!(o.change, Change::Created, "{o:?}");
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "{:?}",
            start.elapsed()
        );
    }

    /// A run that dies between two agents still knows what it wrote.
    #[test]
    fn each_agent_is_recorded_as_soon_as_it_is_written() {
        let d = tempfile::tempdir().unwrap();
        let setup = AgentSetup::new(HostEnv::isolated(d.path()));
        let agents = ["cursor".to_string(), "windsurf".to_string()];
        let mut writes = 0;
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fsutil::steps::with(
                move |step| {
                    writes += usize::from(step == "check");
                    assert!(writes < 2, "killed");
                    Ok(())
                },
                || setup.configure_mcp(&agents, &McpServer::new("/x/cua")),
            )
        }));
        assert!(died.is_err());
        // The hook outlives the panic: replace it.
        let out = fsutil::steps::with(|_| Ok(()), || setup.remove(&agents[..1], Parts::ALL));
        assert_eq!(out.unwrap()[0].change, Change::Removed);
    }
}

#[cfg(all(test, unix))]
mod owner_cli_timeout_tests {
    use super::*;

    #[test]
    fn a_stuck_command_is_stopped() {
        let d = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let e = run_cli_within(
            &HostEnv::isolated(d.path()),
            Path::new("/bin/sleep"),
            &["30".to_string()],
            std::time::Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(e.to_string().contains("didn't finish"), "{e}");
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
    }
}
