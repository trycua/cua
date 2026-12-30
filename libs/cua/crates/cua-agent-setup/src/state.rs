//! `~/.cua/agent-setup.json`: what cua wrote, so `remove` only undoes cua's
//! own changes and `update` knows which skill copies it owns.

use crate::{Error, Result, edit::Format, fsutil};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// State file schema version.
pub const STATE_VERSION: u32 = 1;

/// One MCP entry cua wrote.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpRecord {
    /// Agents that use this config file.
    pub agents: BTreeSet<String>,
    /// File syntax.
    pub format: Format,
    /// Key path of the servers object.
    pub key_path: Vec<String>,
    /// Server name.
    pub name: String,
    /// The exact entry cua wrote.
    pub value: Value,
    /// Whether an entry of that name existed before cua first wrote it (then
    /// `remove` puts the previous value back instead of deleting it).
    #[serde(default)]
    pub previous: Option<Value>,
    /// RFC 3339.
    pub written_at: String,
}

/// One skill copy cua installed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillRecord {
    /// Skill name.
    pub skill: String,
    /// Bundled version at install time.
    pub version: String,
    /// Tree hash of what cua wrote (a differing hash means the user edited it).
    pub hash: String,
    /// Agents that read this skills directory.
    pub agents: BTreeSet<String>,
    /// RFC 3339.
    pub installed_at: String,
    /// Tree hash of cua's copy that `hash` is replacing. Saved before the
    /// folder is touched and cleared after, so a run that dies in between
    /// leaves a folder still known as cua's, whichever copy it holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacing: Option<String>,
}

impl SkillRecord {
    /// Whether a folder with tree hash `hash` is a copy cua wrote, unedited.
    pub fn wrote(&self, hash: &str) -> bool {
        self.hash == hash || self.replacing.as_deref() == Some(hash)
    }
}

/// An agent Cua connected (what the connection status compares against).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ConnectionRecord {
    /// The agent's version when Cua last connected it.
    #[serde(default)]
    pub version: Option<String>,
    /// RFC 3339.
    #[serde(default)]
    pub connected_at: String,
    /// The sign-in Cua copied into Keyvault (never its value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<SignInRecord>,
}

/// A sign-in copy Cua made.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SignInRecord {
    /// The variable a run gets it as.
    pub env: String,
    /// "ChatGPT sign-in for Codex".
    pub label: String,
    /// RFC 3339.
    pub copied_at: String,
}

/// The whole state file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// Schema version.
    #[serde(default)]
    pub version: u32,
    /// Config file path → the `cua` entry cua wrote.
    #[serde(default)]
    pub mcp: BTreeMap<PathBuf, McpRecord>,
    /// Other servers cua registered (`cua-driver`): name → config file
    /// path → entry cua wrote.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<String, BTreeMap<PathBuf, McpRecord>>,
    /// Skill directory → copy cua installed.
    #[serde(default)]
    pub skills: BTreeMap<PathBuf, SkillRecord>,
    /// Config file path → the backup taken before cua first wrote it.
    /// Kept only while cua has an entry in the file: what the user does to it
    /// after that needs a new backup before cua writes it again.
    #[serde(default)]
    pub backups: BTreeMap<PathBuf, PathBuf>,
    /// Agent id → what Cua connected (version, sign-in copy).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub connections: BTreeMap<String, ConnectionRecord>,
}

impl State {
    /// Loads `path`; a missing file is an empty state.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => {
                let mut state: State = serde_json::from_str(&s).map_err(|e| Error::Malformed {
                    path: path.to_path_buf(),
                    detail: format!("invalid state file: {e}"),
                })?;
                // Older versions kept the backup of a file after removing
                // their last entry from it.
                let mut backups = std::mem::take(&mut state.backups);
                backups.retain(|file, _| !state.names_in(file).is_empty());
                state.backups = backups;
                Ok(state)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State {
                version: STATE_VERSION,
                ..Default::default()
            }),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    /// The records of server `name` (`cua` lives in [`State::mcp`]).
    pub fn records(&self, name: &str) -> Option<&BTreeMap<PathBuf, McpRecord>> {
        if name == crate::MCP_SERVER_NAME {
            Some(&self.mcp)
        } else {
            self.servers.get(name)
        }
    }

    /// The record of server `name` in `file`.
    pub fn record(&self, name: &str, file: &Path) -> Option<&McpRecord> {
        self.records(name).and_then(|r| r.get(file))
    }

    /// The records of server `name`, created on first use.
    pub fn records_mut(&mut self, name: &str) -> &mut BTreeMap<PathBuf, McpRecord> {
        if name == crate::MCP_SERVER_NAME {
            &mut self.mcp
        } else {
            self.servers.entry(name.to_string()).or_default()
        }
    }

    /// Makes sure a backup of `file` is on disk before cua writes to it.
    /// Returns the backup when it took one: the first time, or again when the
    /// recorded one is gone or is not a backup of this file.
    pub fn ensure_backup(&mut self, file: &Path) -> Result<Option<PathBuf>> {
        if let Some(b) = self.backups.get(file) {
            if fsutil::is_backup_of(file, b) {
                return Ok(None);
            }
            self.backups.remove(file);
        }
        let taken = fsutil::backup(file)?;
        if let Some(b) = &taken {
            self.backups.insert(file.to_path_buf(), b.clone());
        }
        Ok(taken)
    }

    /// Forgets server `name`'s record in `file`, and the file's backup with
    /// its last record (the backup itself stays on disk).
    pub fn forget(&mut self, name: &str, file: &Path) {
        self.records_mut(name).remove(file);
        if name != crate::MCP_SERVER_NAME && self.servers.get(name).is_some_and(|r| r.is_empty()) {
            self.servers.remove(name);
        }
        if self.names_in(file).is_empty() {
            self.backups.remove(file);
        }
    }

    /// Every server name with a record in `file`, `cua` first.
    pub fn names_in(&self, file: &Path) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(r) = self.mcp.get(file) {
            out.push(r.name.clone());
        }
        for (name, recs) in &self.servers {
            if recs.contains_key(file) {
                out.push(name.clone());
            }
        }
        out
    }

    /// Saves atomically. Only through [`StateTx`], which holds the lock.
    fn save(&mut self, path: &Path) -> Result<()> {
        self.version = STATE_VERSION;
        let mut s =
            serde_json::to_string_pretty(self).map_err(|e| Error::Internal(e.to_string()))?;
        s.push('\n');
        fsutil::atomic_write(path, s.as_bytes())
    }
}

/// The state, loaded to be changed: locked from before it is read until this
/// is dropped, so runs at the same time each see what the others saved.
#[derive(Debug)]
pub struct StateTx {
    state: State,
    path: PathBuf,
    /// `None` for a preview.
    lock: Option<fsutil::FileLock>,
}

impl StateTx {
    /// Waits for other runs to finish with the state file, then loads it.
    pub fn begin(path: &Path) -> Result<Self> {
        let lock = Some(fsutil::FileLock::acquire(path)?);
        Ok(StateTx {
            state: State::load(path)?,
            path: path.to_path_buf(),
            lock,
        })
    }

    /// The state to try changes on: nothing is locked and [`Self::save`]
    /// writes nothing.
    pub fn preview(path: &Path) -> Result<Self> {
        Ok(StateTx {
            state: State::load(path)?,
            path: path.to_path_buf(),
            lock: None,
        })
    }

    /// Saves what changed so far; the lock stays.
    pub fn save(&mut self) -> Result<()> {
        if self.lock.is_none() {
            return Ok(());
        }
        self.state.save(&self.path)
    }
}

impl std::ops::Deref for StateTx {
    type Target = State;
    fn deref(&self) -> &State {
        &self.state
    }
}

impl std::ops::DerefMut for StateTx {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.state
    }
}

/// Now, RFC 3339.
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}
