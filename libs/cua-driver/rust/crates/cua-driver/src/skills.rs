// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver skills {install|update|uninstall|status|path}` —
//! agent skill-pack management.
//!
//! The binary install scripts intentionally do NOT touch the user's
//! `~/.claude/skills/` (etc.) directories — too invasive for an
//! `irm | iex` / `curl | sh` one-liner that the user might be running
//! just to try the binary. Wiring up an agent is the explicit step:
//! `cua-driver connect` and `cua-driver mcp-config --client <agent>` install the skill pack for
//! that agent by default (`--no-skills` opts out; see
//! [`install_for_client`]), and this verb installs it for every detected
//! agent: fetch the versioned skill pack from a matching GitHub release and
//! symlink it into each detected agent's skills dir.
//!
//! ## Subcommands
//!
//! - `install` — fetch + place + symlink (idempotent: re-run is a no-op).
//! - `update` — same as `install --force`: re-fetch even if local copy
//!   already exists, refreshes content. The old copy stays in place until the
//!   new one has downloaded, so a failed refresh changes nothing.
//!   `cua-driver update --apply` and the installers run it after an upgrade
//!   when the pack is already installed.
//! - `--replace-copies` (on `install` and `update`) — turn plain copies of the
//!   pack in agent skills dirs into links, keeping each copy as a backup.
//! - `uninstall [--all]` — remove the agent symlinks this command made; a
//!   link to anywhere else stays. With `--all`, also delete the local copy
//!   under `<HomeDir>/skills/cua-driver/` (and the pre-rename `cua-driver-rs/`
//!   location if present).
//! - `status` — print local install state + per-agent link state.
//! - `path` — print `<HomeDir>/skills/cua-driver` (the local copy).
//!
//! Default install drops only the host platform's deep-dive .md
//! (WINDOWS.md / MACOS.md / LINUX.md — whichever matches). Pass
//! `--all-platforms` to keep all three (useful when assisting users
//! across OSes from one machine).
//!
//! ## Fetch source
//!
//! The default fetch URL is the versioned release asset matched to the
//! binary's own version: `cua-driver-rs-v<v>-skills.tar.gz` from the
//! matching stable or nightly GitHub release tag. This pins the skill
//! content to the binary release so an agent loading the doc knows
//! every example matches the daemon it'll talk to.
//!
//! `--from main` fetches the latest from the `main` branch via the
//! `Skills/cua-driver/` directory (one HTTP call per file — used
//! for bleeding-edge dev validation; not the default).
//!
//! ## Agent detection
//!
//! Same agent dirs as the Swift cua-driver installer detects:
//!
//! - Claude Code: `~/.claude/skills/`
//! - Codex:       `~/.agents/skills/`
//! - Cursor:      `~/.agents/skills/` (shared with Codex and Pi; Cursor also reads `~/.claude/skills/`)
//! - Pi:          `~/.agents/skills/` (shared global location; Pi also reads `~/.pi/agent/skills/`)
//! - DeepSeek Harness: `~/.agents/skills/` (shared with Codex, Pi and Cursor;
//!   DSH's built-in filesystem skill provider scans it next to `~/.dsh/skills/`)
//! - Prime Agent: `~/.prime/agent/skills/`
//! - OpenClaw:    `~/.openclaw/skills/`
//! - OpenCode: `~/.config/opencode/skills/` (macOS / Linux),
//!   `%APPDATA%\opencode\skills\` (Windows)
//! - Antigravity IDE: `~/.gemini/config/skills/` (global skills directory),
//!   plus the legacy `~/.gemini/antigravity/skills/` it still accepts
//! - Antigravity CLI (`agy`): `~/.gemini/antigravity-cli/skills/`
//! - Gemini CLI (legacy): `~/.gemini/skills/`
//! - Hermes: `$HERMES_HOME/skills/` when set, otherwise `~/.hermes/skills/` on
//!   macOS/Linux or `%LOCALAPPDATA%\hermes\skills\` on Windows. This is the
//!   user-level skill space Hermes resolves at agent load time (separate from
//!   the repo-bundled `hermes-agent/skills/` tree, which is read-only and
//!   version-controlled). Hermes' own `computer-use` skill teaches its wrapper
//!   vocabulary; the cua-driver pack provides the platform deep dives.
//!
//! Acts on a given agent when its parent skills dir already exists. For
//! Claude Code, Codex, Pi, Cursor and DeepSeek Harness, whose fresh installs may not create that directory,
//! the explicit `skills install` verb also creates it when the client's own
//! home directory proves that client is installed. Never clobbers an existing
//! `<agent_skills>/cua-driver` link, and never removes one that leads anywhere
//! but to a skill pack it installed — preserves dev users' hand-rolled symlinks.
//! [`classify_link`] is the one place that decides what sits at that path;
//! `install`, `update`, `status`, `mcp-config` and `doctor` all report from it.

use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::bundle::cli_name;
use crate::cli::args::{SkillsCommand, SkillsFetchArgs};

const SKILL_PACK_NAME: &str = "cua-driver";
const STABLE_RELEASE_TAG_PREFIX: &str = "cua-driver-rs-v";
const NIGHTLY_RELEASE_TAG_PREFIX: &str = "nightly-cua-driver-rs-v";
/// Pre-rename name. The skill pack used to install as `cua-driver-rs`
/// (when the Rust port lived at `libs/cua-driver-rs/`). On install /
/// uninstall we sweep this name out of every agent skills dir and the
/// local stage so a user who had the old skill installed ends up with
/// exactly one pack, named consistently with the rest of the binary.
const LEGACY_SKILL_PACK_NAME: &str = "cua-driver-rs";
const SKILL_FILES: &[&str] = &[
    "README.md",
    "SKILL.md",
    "WORKFLOW.md",
    "RUNTIME.md",
    "WINDOWS.md",
    "MACOS.md",
    "LINUX.md",
    "BROWSER.md",
    "RECORDING.md",
    "EMBEDDING.md",
];

/// Files earlier releases shipped in the pack and later ones dropped. A copy
/// may hold them; anything else in a copy belongs to the user.
const RETIRED_SKILL_FILES: &[&str] = &["TESTS.md", "WEB_APPS.md", "VISUAL.md", ".clawhubignore"];

/// Per-host filter: returns the platform-specific docs that should NOT
/// land in the local stage. The skill pack ships docs for all three
/// platforms in the same tarball, but a Windows user has no need for
/// LINUX.md / MACOS.md and vice-versa. SKILL.md still references the
/// matching platform doc by name, so the LLM sees one specific deep
/// dive without two extra files of unused noise.
///
/// Override with `cua-driver skills install --all-platforms` to keep
/// the full set (useful when assisting users across OSes from one
/// machine).
fn excluded_platform_docs(all_platforms: bool) -> &'static [&'static str] {
    if all_platforms {
        return &[];
    }
    #[cfg(target_os = "windows")]
    {
        &["LINUX.md", "MACOS.md"]
    }
    #[cfg(target_os = "linux")]
    {
        &["WINDOWS.md", "MACOS.md"]
    }
    #[cfg(target_os = "macos")]
    {
        &["WINDOWS.md", "LINUX.md"]
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        &[]
    }
}

/// True when the basename matches one of the excluded platform docs.
fn is_excluded_platform_doc(basename: &str, all_platforms: bool) -> bool {
    let excluded = excluded_platform_docs(all_platforms);
    excluded.iter().any(|f| basename.eq_ignore_ascii_case(f))
}

/// Legacy subdir name. `sweep_legacy_skill_pack` removes any skill-pack
/// artifacts that landed here before the rename.
const LEGACY_HOME_SUBDIRECTORY: &str = ".cua-driver-rs";

/// Local install path for the skill pack: `<skills dir>/cua-driver`.
fn local_skill_dir() -> Result<PathBuf> {
    Ok(skills_dir()?.join(SKILL_PACK_NAME))
}

fn skills_dir() -> Result<PathBuf> {
    crate::bundle::app_paths().skills_dir.ok_or_else(|| {
        if cfg!(windows) {
            anyhow!("USERPROFILE not set")
        } else {
            anyhow!("HOME not set")
        }
    })
}

/// The pre-rename home (`~/.cua-driver-rs/`) if it exists on disk.
/// `None` when CUA_DRIVER_RS_HOME is set (the env var overrides both
/// the new and legacy defaults — caller is on their own).
fn legacy_home_dir() -> Option<PathBuf> {
    if std::env::var("CUA_DRIVER_RS_HOME").is_ok() || crate::bundle::is_local_installation() {
        return None;
    }
    // Without the override, the skills dir is `<user home>/.<namespace>/skills`.
    let skills_dir = crate::bundle::app_paths().skills_dir?;
    let p = skills_dir
        .parent()?
        .parent()?
        .join(LEGACY_HOME_SUBDIRECTORY);
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct Agent {
    label: &'static str,
    /// User-relative parent skills dir, expanded at runtime per OS.
    parent: AgentParent,
    /// A client-owned path that positively identifies an installation. When
    /// present, `skills install` may create the missing parent skills dir.
    install_marker: Option<&'static str>,
}

#[derive(Debug, Clone, Copy)]
enum AgentParent {
    /// `<HOME or USERPROFILE>/<segment>`.
    Home(&'static str),
    /// Hermes' effective user skill directory. Unlike the other agents,
    /// Hermes supports an explicit `HERMES_HOME` and uses a native-Windows
    /// default outside `USERPROFILE`.
    Hermes,
    /// `<APPDATA>/<segment>` (Windows roaming app config).
    ///
    /// `#[allow(dead_code)]`: constructed only inside `#[cfg(windows)]`
    /// AGENTS entries (OpenCode on Windows reads from `%APPDATA%`) and
    /// matched only inside `#[cfg(windows)]` arms of `parent_path`. The
    /// enum variant itself sits in cross-platform code so rustc's
    /// post-cfg-strip dead-code pass flags it on macOS/Linux even though
    /// the Windows build uses it.
    #[allow(dead_code)]
    AppData(&'static str),
}

const AGENTS: &[Agent] = &[
    Agent {
        label: "Claude Code",
        parent: AgentParent::Home(".claude/skills"),
        install_marker: Some(".claude"),
    },
    Agent {
        label: "Codex",
        parent: AgentParent::Home(".agents/skills"),
        install_marker: Some(".codex"),
    },
    Agent {
        label: "Pi",
        // Pi discovers both ~/.pi/agent/skills and ~/.agents/skills. Reuse the
        // latter so Pi + Codex converge on one managed cua-driver link instead
        // of making Pi report a duplicate skill-name collision.
        parent: AgentParent::Home(".agents/skills"),
        install_marker: Some(".pi/agent"),
    },
    Agent {
        label: "Cursor",
        // Cursor loads ~/.agents/skills too. Reuse it so Cursor, Codex and Pi
        // converge on one managed cua-driver link.
        parent: AgentParent::Home(".agents/skills"),
        install_marker: Some(".cursor"),
    },
    Agent {
        label: "DeepSeek Harness",
        // The skill provider DSH mounts by default scans ~/.agents/skills as
        // well as ~/.dsh/skills, and warns when both hold the same skill name.
        // Sharing the Codex/Pi/Cursor link avoids that duplicate.
        parent: AgentParent::Home(".agents/skills"),
        install_marker: Some(".dsh"),
    },
    Agent {
        label: "Prime Agent",
        parent: AgentParent::Home(".prime/agent/skills"),
        install_marker: None,
    },
    Agent {
        label: "OpenClaw",
        parent: AgentParent::Home(".openclaw/skills"),
        install_marker: None,
    },
    #[cfg(windows)]
    Agent {
        label: "OpenCode",
        parent: AgentParent::AppData("opencode/skills"),
        install_marker: None,
    },
    #[cfg(not(windows))]
    Agent {
        label: "OpenCode",
        parent: AgentParent::Home(".config/opencode/skills"),
        install_marker: None,
    },
    Agent {
        label: "Antigravity IDE",
        parent: AgentParent::Home(".gemini/config/skills"),
        install_marker: None,
    },
    Agent {
        label: "Antigravity IDE (legacy dir)",
        parent: AgentParent::Home(".gemini/antigravity/skills"),
        install_marker: None,
    },
    Agent {
        label: "Antigravity CLI",
        parent: AgentParent::Home(".gemini/antigravity-cli/skills"),
        install_marker: None,
    },
    Agent {
        label: "Gemini CLI (legacy)",
        parent: AgentParent::Home(".gemini/skills"),
        install_marker: None,
    },
    // Hermes (NousResearch/hermes-agent) resolves user skills from its
    // effective home at agent load time. `HERMES_HOME` can select a custom
    // home or profile; otherwise Hermes uses `~/.hermes` on macOS/Linux and
    // `%LOCALAPPDATA%\hermes` on native Windows. Hermes' bundled
    // `skills/computer-use/SKILL.md` teaches the wrapper vocabulary; this
    // pack adds the platform-specific deep dives.
    Agent {
        label: "Hermes",
        parent: AgentParent::Hermes,
        install_marker: None,
    },
];

fn hermes_skills_dir_from_env() -> Result<PathBuf> {
    resolve_hermes_skills_dir(
        std::env::var("HERMES_HOME").ok().as_deref(),
        default_hermes_home,
    )
}

fn resolve_hermes_skills_dir(
    override_home: Option<&str>,
    default_home: impl FnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    let home = match override_home.map(str::trim).filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => default_home()?,
    };
    Ok(home.join("skills"))
}

#[cfg(not(windows))]
fn default_hermes_home() -> Result<PathBuf> {
    unix_hermes_home(std::env::var("HOME").ok().as_deref())
}

#[cfg(any(not(windows), test))]
fn unix_hermes_home(home: Option<&str>) -> Result<PathBuf> {
    let home = home
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| anyhow!("HOME not set"))?;
    Ok(PathBuf::from(home).join(".hermes"))
}

#[cfg(windows)]
fn default_hermes_home() -> Result<PathBuf> {
    windows_hermes_home(
        std::env::var("LOCALAPPDATA").ok().as_deref(),
        std::env::var("USERPROFILE").ok().as_deref(),
    )
}

#[cfg(any(windows, test))]
fn windows_hermes_home(local_appdata: Option<&str>, userprofile: Option<&str>) -> Result<PathBuf> {
    if let Some(path) = local_appdata.map(str::trim).filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path).join("hermes"));
    }
    let profile = userprofile
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| anyhow!("LOCALAPPDATA and USERPROFILE not set"))?;
    Ok(PathBuf::from(profile)
        .join("AppData")
        .join("Local")
        .join("hermes"))
}

impl Agent {
    /// The folder `parent_path` is resolved in: the user's home, `%APPDATA%`
    /// or Hermes' home.
    fn base_path(&self) -> Result<PathBuf> {
        match self.parent {
            AgentParent::Home(_) => {
                #[cfg(windows)]
                let base =
                    std::env::var("USERPROFILE").map_err(|_| anyhow!("USERPROFILE not set"))?;
                #[cfg(not(windows))]
                let base = std::env::var("HOME").map_err(|_| anyhow!("HOME not set"))?;
                Ok(PathBuf::from(base))
            }
            AgentParent::Hermes => {
                let skills = hermes_skills_dir_from_env()?;
                Ok(skills.parent().map(Path::to_path_buf).unwrap_or(skills))
            }
            AgentParent::AppData(_) => {
                #[cfg(windows)]
                let base = std::env::var("APPDATA").map_err(|_| anyhow!("APPDATA not set"))?;
                #[cfg(not(windows))]
                let base = std::env::var("HOME").map_err(|_| anyhow!("HOME not set"))?;
                Ok(PathBuf::from(base))
            }
        }
    }
    fn parent_path(&self) -> Result<PathBuf> {
        match self.parent {
            AgentParent::Home(seg) | AgentParent::AppData(seg) => Ok(self
                .base_path()?
                .join(seg.replace('/', std::path::MAIN_SEPARATOR_STR))),
            AgentParent::Hermes => hermes_skills_dir_from_env(),
        }
    }
    fn install_marker_path(&self) -> Result<Option<PathBuf>> {
        let Some(marker) = self.install_marker else {
            return Ok(None);
        };
        #[cfg(windows)]
        let base = std::env::var("USERPROFILE").map_err(|_| anyhow!("USERPROFILE not set"))?;
        #[cfg(not(windows))]
        let base = std::env::var("HOME").map_err(|_| anyhow!("HOME not set"))?;
        Ok(Some(PathBuf::from(base).join(marker)))
    }
}

// ── Public dispatcher ─────────────────────────────────────────────────────

pub fn run(command: SkillsCommand) {
    let (name, result) = match command {
        SkillsCommand::Install { fetch, force } => ("install", install(&fetch, force)),
        SkillsCommand::Update(fetch) => ("update", install(&fetch, true)),
        SkillsCommand::Uninstall { all } => ("uninstall", uninstall(all)),
        SkillsCommand::Status => ("status", status()),
        SkillsCommand::Path => ("path", print_path()),
    };
    if let Err(e) = result {
        // `anyhow::Error`'s default Display only prints the outermost
        // context. Use alternate Display so failures include the source
        // URL and the underlying HTTP, extraction, or filesystem error.
        eprintln!("{} skills {name}: {e:#}", cli_name());
        crate::cli::exit(1);
    }
}

// ── install / update ──────────────────────────────────────────────────────

fn install(fetch: &SkillsFetchArgs, force: bool) -> Result<()> {
    let from_main = fetch.from.is_some();
    // `--all-platforms` opts INTO keeping LINUX.md / MACOS.md / WINDOWS.md
    // for every host. Default is host-only — only the matching platform's
    // doc is kept, the other two are skipped during fetch.
    let all_platforms = fetch.all_platforms;

    let local = local_skill_dir()?;

    // Sweep the legacy `cua-driver-rs`-named pack out FIRST so the
    // post-install state has exactly one skill pack at the new name.
    // Done before fetch so a fresh install on a previously-installed
    // machine doesn't leave orphan links pointing at a stale local dir.
    sweep_legacy_skill_pack(&local);

    let already_present = local.join("SKILL.md").exists();

    if already_present && force && is_symlink_or_junction(&local) {
        // A developer's hand-rolled setup; `mcp-config` leaves it alone too.
        println!(
            "Skill pack at {} is a link to {}; that folder was left as it is",
            local.display(),
            link_target(&local).display()
        );
    } else if !already_present || force {
        fetch_into(&local, from_main, all_platforms)
            .with_context(|| format!("failed to fetch skill pack to {}", local.display()))?;
        println!("✅ Skill pack at {}", local.display());
    } else {
        println!(
            "✅ Skill pack already at {} (use `{} skills update` to refresh)",
            local.display(),
            cli_name()
        );
    }

    let mut detected_any = false;
    for agent in AGENTS {
        match link_agent(*agent, &local) {
            Ok(LinkStatus::Created | LinkStatus::Existing | LinkStatus::Left) => {
                detected_any = true
            }
            Ok(LinkStatus::NotDetected) => {}
            Err(e) => eprintln!("  warning: failed to link {}: {e}", agent.label),
        }
    }
    if !detected_any {
        println!("(No supported agent installation or skills directory detected. Install an agent, then re-run.)");
    }

    // Last, so the paths that will not receive this pack are what the user
    // reads at the end. Agents that share a folder are reported once.
    let version = pack_version(&local);
    let mut refused = false;
    for link in agent_links(&local) {
        if fetch.replace_copies && matches!(link.state, LinkState::Copy { .. }) {
            match replace_copy(&link, &local) {
                Ok(backup) => println!(
                    "  ✅ replaced the {} copy at {} with a link to the skill pack (old copy kept at {})",
                    link.agents(),
                    link.path.display(),
                    backup.display()
                ),
                Err(e) => {
                    refused = true;
                    eprintln!(
                        "  warning: did not replace the {} copy at {}: {e:#}",
                        link.agents(),
                        link.path.display()
                    );
                }
            }
        } else if let Some(problem) = link.problem(version.as_deref()) {
            eprintln!("  warning: {problem}");
        }
    }
    if refused {
        bail!("not every plain copy was replaced (see the warnings above)");
    }
    Ok(())
}

// ── what sits at an agent's skill path ────────────────────────────────────

/// What sits at an agent's `<skills dir>/cua-driver`, relative to the local
/// skill pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkState {
    /// Nothing is there.
    Missing,
    /// It resolves to the local pack, so the agent reads what `skills update`
    /// installs.
    Linked,
    /// A link this command made whose target is gone. Safe to recreate.
    Broken { target: PathBuf },
    /// Somebody's own link to another place.
    Custom { target: PathBuf },
    /// A plain directory holding a copy of the cua-driver skill, frozen at
    /// `version` (`None` when its `SKILL.md` declares none).
    Copy { version: Option<String> },
    /// A file, or a directory that is not a cua-driver skill.
    Unrecognized { directory: bool },
}

/// One agent skill path and every agent that reads it.
#[derive(Debug, Clone)]
pub(crate) struct AgentLink {
    pub(crate) labels: Vec<&'static str>,
    /// The folder the agent's skills dir is resolved in.
    base: PathBuf,
    pub(crate) path: PathBuf,
    pub(crate) state: LinkState,
}

impl AgentLink {
    pub(crate) fn agents(&self) -> String {
        self.labels.join(", ")
    }

    /// Why the agent will not follow the local pack (`pack_version`), and what
    /// to do about it. `None` when it does, or when nothing is there yet.
    pub(crate) fn problem(&self, pack_version: Option<&str>) -> Option<String> {
        let (agents, path, cli) = (self.agents(), self.path.display(), cli_name());
        match &self.state {
            LinkState::Missing | LinkState::Linked => None,
            LinkState::Broken { target } => Some(format!(
                "{agents}: the link at {path} points to {}, which is gone. \
                 Run `{cli} skills install` to repair it.",
                target.display()
            )),
            LinkState::Custom { target } => Some(format!(
                "{agents}: {path} is a custom link to {}, not to the local skill pack. \
                 It was left alone and does not follow `{cli} skills update`.",
                target.display()
            )),
            LinkState::Copy { version } => Some(format!(
                "{agents}: {path} is a plain directory copy, not a link, so it will NOT receive \
                 updates ({}). Replace it with a link: `{cli} skills update --replace-copies`",
                version_drift(version.as_deref(), pack_version)
            )),
            LinkState::Unrecognized { directory } => Some(format!(
                "{agents}: {path} is a {} that is not a cua-driver skill, so it was left alone \
                 and this agent will NOT receive updates. Move it away, then run \
                 `{cli} skills install`.",
                if *directory { "directory" } else { "file" }
            )),
        }
    }
}

/// `0.73.1 -> 0.89.0`, or words when either side is unknown or they match.
fn version_drift(copy: Option<&str>, pack: Option<&str>) -> String {
    let (copy, pack) = (
        copy.unwrap_or("unknown version"),
        pack.unwrap_or("unknown version"),
    );
    if copy == pack {
        format!("both {copy} for now")
    } else {
        format!("{copy} -> {pack}")
    }
}

/// The version in a pack directory's `SKILL.md`, when it has one.
fn pack_version(dir: &Path) -> Option<String> {
    installed_version(dir).ok().flatten()
}

/// `Err` when `dir` does not hold a cua-driver skill.
fn installed_version(dir: &Path) -> Result<Option<String>> {
    let text = fs::read_to_string(dir.join("SKILL.md"))?;
    cua_driver_core::mcp_skills::installed_skill_version(&text).map_err(|e| anyhow!(e))
}

/// The one classifier of an agent's skill path. Never follows the path itself
/// except to ask whether it ends at `local`.
pub(crate) fn classify_link(link: &Path, local: &Path) -> LinkState {
    let Ok(metadata) = link.symlink_metadata() else {
        return LinkState::Missing;
    };
    // Compared resolved: a skills dir that is itself a link into the driver
    // home holds the local pack, not a copy of it.
    let resolved = fs::canonicalize(link).ok();
    if resolved.is_some() && resolved == fs::canonicalize(local).ok() {
        return LinkState::Linked;
    }
    if is_symlink_or_junction(link) {
        let target = link_target(link);
        return if resolved.is_none() && is_managed_target(&target, local) {
            LinkState::Broken { target }
        } else {
            LinkState::Custom { target }
        };
    }
    if !metadata.is_dir() {
        return LinkState::Unrecognized { directory: false };
    }
    match installed_version(link) {
        Ok(version) => LinkState::Copy { version },
        Err(_) => LinkState::Unrecognized { directory: true },
    }
}

/// Where a link points, as an absolute path.
fn link_target(link: &Path) -> PathBuf {
    let target = fs::read_link(link).unwrap_or_default();
    link.parent()
        .map(|parent| parent.join(&target))
        .unwrap_or(target)
}

/// Whether this command could have made a link to `target`: the local pack, or
/// one of the pre-rename places [`sweep_legacy_skill_pack`] removes.
fn is_managed_target(target: &Path, local: &Path) -> bool {
    let named = [SKILL_PACK_NAME, LEGACY_SKILL_PACK_NAME]
        .iter()
        .any(|name| target.ends_with(name));
    named
        && target.parent().is_some_and(|skills| {
            Some(skills) == local.parent()
                || skills.ends_with(Path::new(LEGACY_HOME_SUBDIRECTORY).join("skills"))
        })
}

/// Whether `link` is a link this command made, so that it may remove it: it
/// resolves to the local pack, or names a place this command installs to. Any
/// other link is somebody's own, or belongs to another Driver installation.
fn is_managed_link(link: &Path, local: &Path) -> bool {
    is_symlink_or_junction(link)
        && (classify_link(link, local) == LinkState::Linked
            || is_managed_target(&link_target(link), local))
}

/// Every agent skills dir on this computer, one entry per path.
fn agent_links(local: &Path) -> Vec<AgentLink> {
    let mut links: Vec<AgentLink> = Vec::new();
    for agent in AGENTS {
        let (Ok(base), Ok(parent)) = (agent.base_path(), agent.parent_path()) else {
            continue;
        };
        if !parent.is_dir() {
            continue;
        }
        let path = parent.join(SKILL_PACK_NAME);
        match links.iter_mut().find(|link| link.path == path) {
            Some(link) => link.labels.push(agent.label),
            None => links.push(AgentLink {
                labels: vec![agent.label],
                base,
                state: classify_link(&path, local),
                path,
            }),
        }
    }
    links
}

/// The installed skill pack as `doctor` reports it.
pub(crate) struct InstalledPack {
    pub(crate) path: PathBuf,
    /// Set when the pack is a link to somebody's checkout.
    pub(crate) linked_to: Option<PathBuf>,
    pub(crate) version: Option<String>,
    pub(crate) links: Vec<AgentLink>,
}

/// The local pack and every agent path, or `None` when no pack is installed.
pub(crate) fn installed_pack() -> Option<InstalledPack> {
    let path = local_skill_dir().ok().filter(|path| path.exists())?;
    Some(InstalledPack {
        linked_to: is_symlink_or_junction(&path).then(|| link_target(&path)),
        version: pack_version(&path),
        links: agent_links(&path),
        path,
    })
}

/// Turn a plain copy of the skill into a link to `local`, and return where the
/// copy went. The copy is moved, never deleted: an edited pack file cannot be
/// told from an old one. Anything unexpected refuses and changes nothing.
fn replace_copy(link: &AgentLink, local: &Path) -> Result<PathBuf> {
    let path = &link.path;
    // The move must act on the agent's own folder, not on wherever a linked
    // skills dir (a dotfiles checkout, for example) leads.
    if let Some(linked) = path
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != link.base)
        .find(|dir| is_symlink_or_junction(dir))
    {
        bail!(
            "{} is itself a link; replace the copy where that folder really is",
            linked.display()
        );
    }
    if !matches!(classify_link(path, local), LinkState::Copy { .. }) {
        bail!("it is not a plain copy of the cua-driver skill");
    }
    installed_version(local)
        .with_context(|| format!("no usable skill pack at {}", local.display()))?;
    let mut extra = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // `DirEntry::file_type` does not follow links.
        let known = entry.file_type()?.is_file()
            && (name == ".DS_Store"
                || SKILL_FILES.contains(&name.as_str())
                || RETIRED_SKILL_FILES.contains(&name.as_str()));
        if !known {
            extra.push(name);
        }
    }
    if !extra.is_empty() {
        extra.sort();
        bail!(
            "it holds files that are not part of the skill pack ({}); move them elsewhere and re-run",
            extra.join(", ")
        );
    }

    let backup = backup_path(link, local)?;
    fs::rename(path, &backup)
        .with_context(|| format!("could not move it to {}", backup.display()))?;
    if let Err(error) = make_dir_symlink(local, path) {
        return Err(match fs::rename(&backup, path) {
            Ok(()) => error.context("could not create the link; the copy was put back"),
            Err(restore) => error.context(format!(
                "could not create the link or put the copy back ({restore}); it is at {}",
                backup.display()
            )),
        });
    }
    Ok(backup)
}

/// `<driver home>/skill-backups/<agent folder>-<unix time>`: outside every
/// agent's skills dir, where a second copy would load as a duplicate skill.
fn backup_path(link: &AgentLink, local: &Path) -> Result<PathBuf> {
    let backups = local
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| anyhow!("no driver home above {}", local.display()))?
        .join("skill-backups");
    fs::create_dir_all(&backups).with_context(|| format!("create {}", backups.display()))?;
    let folder = link
        .path
        .parent()
        .and_then(|parent| parent.strip_prefix(&link.base).ok())
        .map(|folder| folder.to_string_lossy().replace(['/', '\\', '.'], "-"))
        .unwrap_or_default();
    let backup = backups.join(format!(
        "{}-{}",
        folder.trim_matches('-'),
        crate::version_check::unix_now()
    ));
    if backup.symlink_metadata().is_ok() {
        bail!("{} already exists; re-run in a second", backup.display());
    }
    Ok(backup)
}

/// Best-effort removal of any pre-rename skill pack. Three legacy
/// locations are swept:
/// 1. `<HomeDir>/skills/cua-driver-rs/`       — old pack NAME under new home dir
/// 2. `<LegacyHomeDir>/skills/cua-driver/`    — new pack NAME under old home dir
/// 3. `<LegacyHomeDir>/skills/cua-driver-rs/` — old pack NAME under old home dir
///
/// Plus every `<agent_skills>/cua-driver-rs` symlink/junction that leads to one
/// of them or to the local pack.
///
/// Then attempts to remove the empty `<LegacyHomeDir>/skills/` and
/// `<LegacyHomeDir>/` themselves so the dot-folder doesn't linger.
/// Only when those dirs are actually empty — never blows away a
/// legacy install that still has packages/ alongside.
///
/// Runs at the start of `install` / `update` so a user who had any
/// flavour of the legacy layout installed gets cleanly migrated
/// without having to run `skills uninstall` first.
///
/// Silent on failure — this is a UX nicety, not a correctness boundary.
/// The new pack still installs even if a stale junction can't be cleaned.
fn sweep_legacy_skill_pack(local: &Path) {
    // (1) Old pack NAME under new home dir.
    if let Ok(skills_dir) = skills_dir() {
        let legacy_local = skills_dir.join(LEGACY_SKILL_PACK_NAME);
        if legacy_local.exists() {
            if let Err(e) = fs::remove_dir_all(&legacy_local) {
                eprintln!(
                    "  warning: could not remove legacy local pack at {}: {e}",
                    legacy_local.display()
                );
            } else {
                println!(
                    "  cleaned up legacy local pack at {}",
                    legacy_local.display()
                );
            }
        }
    }
    // (2) + (3) Any pack name under the pre-rename home dir, then try
    // to remove the empty skills/ + home/ dirs themselves.
    if let Some(legacy_home) = legacy_home_dir() {
        let legacy_skills_dir = legacy_home.join("skills");
        for name in [SKILL_PACK_NAME, LEGACY_SKILL_PACK_NAME] {
            let dir = legacy_skills_dir.join(name);
            if dir.exists() {
                if let Err(e) = fs::remove_dir_all(&dir) {
                    eprintln!(
                        "  warning: could not remove legacy pack at {}: {e}",
                        dir.display()
                    );
                } else {
                    println!("  cleaned up legacy local pack at {}", dir.display());
                }
            }
        }
        // remove_dir refuses to delete non-empty dirs — safe to ignore
        // errors here, and intentional: a legacy install that still has
        // packages/ alongside the (now-emptied) skills/ keeps its
        // dot-folder.
        let _ = fs::remove_dir(&legacy_skills_dir);
        let _ = fs::remove_dir(&legacy_home);
    }
    // Agent links named `<parent>/cua-driver-rs`.
    for agent in AGENTS {
        let parent = match agent.parent_path() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let legacy_link = parent.join(LEGACY_SKILL_PACK_NAME);
        if !parent.exists() || legacy_link.symlink_metadata().is_err() {
            continue;
        }
        if !is_managed_link(&legacy_link, local) {
            // A real directory or somebody's own link — don't clobber
            // user-managed content.
            continue;
        }
        if let Err(e) = remove_link(&legacy_link) {
            eprintln!(
                "  warning: could not remove legacy {} link at {}: {e}",
                agent.label,
                legacy_link.display()
            );
        } else {
            println!(
                "  cleaned up legacy {} link at {}",
                agent.label,
                legacy_link.display()
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkStatus {
    Created,
    /// Already resolves to the local pack.
    Existing,
    /// Something else is there; [`AgentLink::problem`] says what.
    Left,
    NotDetected,
}

fn ensure_skills_parent(parent: &Path, install_marker: Option<&Path>) -> Result<bool> {
    if parent.is_dir() {
        return Ok(true);
    }
    if parent.symlink_metadata().is_ok() {
        bail!(
            "skills path exists but is not a directory: {}",
            parent.display()
        );
    }
    if !install_marker.is_some_and(Path::is_dir) {
        return Ok(false);
    }
    fs::create_dir_all(parent)
        .with_context(|| format!("create skills directory {}", parent.display()))?;
    Ok(true)
}

/// Links one detected agent and reports whether the link was created, already
/// present, left because something else is there, or skipped because neither a
/// skills directory nor installation marker exists.
fn link_agent(agent: Agent, local_skill_dir: &Path) -> Result<LinkStatus> {
    let parent = agent.parent_path()?;
    let install_marker = agent.install_marker_path()?;
    link_agent_paths(
        agent.label,
        &parent,
        install_marker.as_deref(),
        local_skill_dir,
    )
}

fn link_agent_paths(
    agent_label: &str,
    parent: &Path,
    install_marker: Option<&Path>,
    local_skill_dir: &Path,
) -> Result<LinkStatus> {
    link_agent_paths_with(agent_label, parent, install_marker, local_skill_dir, true)
}

/// [`link_agent_paths`] with the progress lines switched off for callers whose
/// stdout carries something else (`mcp-config`).
fn link_agent_paths_with(
    agent_label: &str,
    parent: &Path,
    install_marker: Option<&Path>,
    local_skill_dir: &Path,
    chatty: bool,
) -> Result<LinkStatus> {
    if !ensure_skills_parent(parent, install_marker)? {
        return Ok(LinkStatus::NotDetected);
    }
    let link = parent.join(SKILL_PACK_NAME);
    match classify_link(&link, local_skill_dir) {
        LinkState::Missing => {}
        LinkState::Linked => {
            if chatty {
                println!(
                    "  {} skill link already exists at {} (skipping)",
                    agent_label,
                    link.display()
                );
            }
            return Ok(LinkStatus::Existing);
        }
        LinkState::Broken { .. } => {
            remove_link(&link)
                .with_context(|| format!("remove the stale link at {}", link.display()))?;
            if chatty {
                println!(
                    "  cleaned up stale {} link at {}",
                    agent_label,
                    link.display()
                );
            }
        }
        LinkState::Custom { .. } | LinkState::Copy { .. } | LinkState::Unrecognized { .. } => {
            return Ok(LinkStatus::Left)
        }
    }
    make_dir_symlink(local_skill_dir, &link).with_context(|| {
        format!(
            "symlink {} -> {}",
            link.display(),
            local_skill_dir.display()
        )
    })?;
    if chatty {
        println!("  ✅ linked {} skill at {}", agent_label, link.display());
    }
    Ok(LinkStatus::Created)
}

#[cfg(windows)]
fn make_dir_symlink(target: &Path, link: &Path) -> Result<()> {
    // NTFS directory junction: works without admin/Developer Mode,
    // unlike `std::os::windows::fs::symlink_dir`. Shell out to cmd's
    // `mklink /J` — the canonical way to create a junction from a
    // standard user token.
    let target: PathBuf = target.components().collect();
    let link: PathBuf = link.components().collect();
    let status = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        bail!("mklink /J exited with {:?}", status.code());
    }
    Ok(())
}

#[cfg(not(windows))]
fn make_dir_symlink(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}

// ── default install for `mcp-config --client <agent>` ─────────────────────

/// The agents whose skills directory `cua-driver mcp-config --client <client>`
/// installs the skill pack into. A client with no known skills directory
/// (Qwen Code, Factory Droid, ZCode) maps to none.
fn client_agents(client: &str) -> Vec<Agent> {
    let labels: &[&str] = match client {
        "claude" | "claude-code" => &["Claude Code"],
        "codex" => &["Codex"],
        "cursor" => &["Cursor"],
        "openclaw" => &["OpenClaw"],
        "opencode" => &["OpenCode"],
        "hermes" => &["Hermes"],
        "antigravity" | "gemini" => &["Antigravity IDE", "Antigravity CLI"],
        "pi" => &["Pi"],
        "prime-agent" => &["Prime Agent"],
        "deepseek-harness" => &["DeepSeek Harness"],
        _ => &[],
    };
    AGENTS
        .iter()
        .filter(|agent| labels.contains(&agent.label))
        .copied()
        .collect()
}

/// How one `mcp-config --client` run left the skill pack.
#[derive(Debug, PartialEq, Eq)]
pub enum ClientSkills {
    /// The client has no skills directory to install into.
    Unsupported,
    /// The pack is installed.
    Installed {
        /// Linked for these agents; `true` when this run created the link.
        links: Vec<(&'static str, PathBuf, bool)>,
        /// Why other agents of this client do not follow the pack.
        left: Vec<String>,
    },
    /// The client's own folder is not on this computer yet.
    NotFound(Vec<&'static str>),
}

/// Install the skill pack for the agent behind `cua-driver mcp-config
/// --client <client>`, the default when that command wires up an agent.
///
/// The pack is the one compiled into this binary, so it matches the driver the
/// agent is about to start and needs no network. It lands where the explicit
/// `skills install` puts it: a local copy under `<HomeDir>/skills/cua-driver`
/// and a link to it from the agent's skills directory. The agent was named on
/// the command line, so its skills directory is created when the agent's own
/// folder (`~/.claude`, `~/.config/opencode`, ...) exists. A link or folder
/// that is already there is never replaced, and nothing goes to stdout.
pub fn install_for_client(client: &str) -> Result<ClientSkills> {
    let agents = client_agents(client);
    if agents.is_empty() {
        return Ok(ClientSkills::Unsupported);
    }
    let local = local_skill_dir()?;
    let mut staged = false;
    let mut links = Vec::new();
    let mut left = Vec::new();
    let mut missing = Vec::new();
    for agent in agents {
        let parent = agent.parent_path()?;
        let marker = agent
            .install_marker_path()?
            .filter(|marker| marker.is_dir())
            .or_else(|| parent.parent().map(Path::to_path_buf));
        if !(parent.is_dir() || marker.as_deref().is_some_and(Path::is_dir)) {
            missing.push(agent.label);
            continue;
        }
        if !staged {
            stage_embedded(&local)?;
            staged = true;
        }
        let path = parent.join(SKILL_PACK_NAME);
        match link_agent_paths_with(agent.label, &parent, marker.as_deref(), &local, false)? {
            LinkStatus::Created => links.push((agent.label, path, true)),
            LinkStatus::Existing => links.push((agent.label, path, false)),
            LinkStatus::Left => left.extend(
                AgentLink {
                    labels: vec![agent.label],
                    base: agent.base_path()?,
                    state: classify_link(&path, &local),
                    path,
                }
                .problem(pack_version(&local).as_deref()),
            ),
            LinkStatus::NotDetected => missing.push(agent.label),
        }
    }
    Ok(if links.is_empty() && left.is_empty() {
        ClientSkills::NotFound(missing)
    } else {
        ClientSkills::Installed { links, left }
    })
}

/// Write the skill files compiled into this binary to `dest`, host platform
/// only, changing only files whose content differs. A `dest` that is itself a
/// link is somebody's checkout (a developer's hand-rolled setup): leave it be.
fn stage_embedded(dest: &Path) -> Result<()> {
    if is_symlink_or_junction(dest) {
        return Ok(());
    }
    fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;
    for (name, text) in cua_driver_core::mcp_skills::embedded_files() {
        if is_excluded_platform_doc(name, false) {
            continue;
        }
        let path = dest.join(name);
        if fs::read_to_string(&path).is_ok_and(|current| current == *text) {
            continue;
        }
        fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

/// The one line `mcp-config --client <client>` prints (to stderr, so the
/// config on stdout stays pasteable) about the skill pack, or `None` when the
/// client has no skills directory.
pub fn install_for_client_line(client: &str) -> Option<String> {
    client_skills_line(client, install_for_client(client))
}

fn client_skills_line(client: &str, outcome: Result<ClientSkills>) -> Option<String> {
    let cli = cli_name();
    match outcome {
        Ok(ClientSkills::Unsupported) => None,
        Ok(ClientSkills::Installed { links, left }) => {
            if links.is_empty() {
                return Some(format!("{cli}: {}", left.join(" ")));
            }
            let names = links
                .iter()
                .map(|(label, _, _)| *label)
                .collect::<Vec<_>>()
                .join(", ");
            let paths = links
                .iter()
                .map(|(_, path, _)| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let mut line = if links.iter().all(|(_, _, created)| !created) {
                format!("{cli}: the skill pack for {names} is already installed at {paths}.")
            } else {
                format!(
                    "{cli}: installed the skill pack for {names} at {paths} \
                     (skip with --no-skills, remove with `{cli} skills uninstall`)."
                )
            };
            for problem in left {
                line.push(' ');
                line.push_str(&problem);
            }
            Some(line)
        }
        Ok(ClientSkills::NotFound(labels)) => Some(format!(
            "{cli}: no {} folder found yet, so the skill pack was not installed. \
             Run `{cli} skills install` once the agent has started.",
            labels.join(" or ")
        )),
        Err(error) => Some(format!(
            "{cli}: could not install the skill pack for {client}: {error:#}. \
             Run `{cli} skills install` to retry."
        )),
    }
}

// ── fetch ──────────────────────────────────────────────────────────────────

/// Replace the pack at `dest` with a freshly downloaded one. The download goes
/// to a sibling folder first, so a failed or killed refresh leaves the
/// installed pack, and every agent linked to it, as it was.
fn fetch_into(dest: &Path, from_main: bool, all_platforms: bool) -> Result<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", dest.display()))?;
    fs::create_dir_all(parent)?;
    let staging = parent.join(format!(".{SKILL_PACK_NAME}.new-{}", std::process::id()));
    let result = fs::create_dir(&staging)
        .map_err(Into::into)
        .and_then(|()| download_pack(&staging, from_main, all_platforms))
        .and_then(|()| swap_pack(&staging, dest));
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

/// Move `staging` to `dest`, putting the previous `dest` back if that fails.
fn swap_pack(staging: &Path, dest: &Path) -> Result<()> {
    installed_version(staging).context("the downloaded skill pack has no usable SKILL.md")?;
    if dest.symlink_metadata().is_err() {
        return fs::rename(staging, dest).map_err(Into::into);
    }
    let old = dest.with_file_name(format!(".{SKILL_PACK_NAME}.old-{}", std::process::id()));
    fs::rename(dest, &old)?;
    if let Err(error) = fs::rename(staging, dest) {
        fs::rename(&old, dest)
            .with_context(|| format!("put back the previous pack from {}", old.display()))?;
        return Err(error.into());
    }
    let removed = if is_symlink_or_junction(&old) {
        remove_link(&old)
    } else {
        fs::remove_dir_all(&old).map_err(Into::into)
    };
    if let Err(error) = removed {
        eprintln!(
            "  warning: could not remove the previous pack at {}: {error}",
            old.display()
        );
    }
    Ok(())
}

fn download_pack(dest: &Path, from_main: bool, all_platforms: bool) -> Result<()> {
    if from_main {
        // Per-file raw GitHub fetch — used for bleeding-edge dev validation.
        let base = "https://raw.githubusercontent.com/trycua/cua/main/libs/cua-driver/rust/Skills/cua-driver";
        for f in SKILL_FILES {
            if is_excluded_platform_doc(f, all_platforms) {
                continue;
            }
            let url = format!("{base}/{f}");
            let body = http_get_text(&url).with_context(|| format!("GET {url}"))?;
            fs::write(dest.join(f), body)?;
        }
        return Ok(());
    }

    // Versioned release asset.
    let version = env!("CARGO_PKG_VERSION");
    let url = skill_release_url(version);
    let bytes = http_get_bytes(&url).with_context(|| format!("GET {url}"))?;
    extract_tar_gz(&bytes, dest, all_platforms)
}

fn skill_release_url(version: &str) -> String {
    let tag_prefix = if is_nightly_version(version) {
        NIGHTLY_RELEASE_TAG_PREFIX
    } else {
        STABLE_RELEASE_TAG_PREFIX
    };
    format!(
        "https://github.com/trycua/cua/releases/download/{tag_prefix}{version}/\
         {STABLE_RELEASE_TAG_PREFIX}{version}-skills.tar.gz"
    )
}

fn is_nightly_version(version: &str) -> bool {
    let Ok(version) = semver::Version::parse(version) else {
        return false;
    };
    if !version.build.is_empty() {
        return false;
    }
    let parts = version.pre.as_str().split('.').collect::<Vec<_>>();
    matches!(parts.as_slice(), ["nightly", date, run]
        if date.len() == 8
            && date.bytes().all(|byte| byte.is_ascii_digit())
            && !run.is_empty()
            && !run.starts_with('0')
            && run.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Bounded, so an installer that refreshes the pack never hangs on a stalled
/// connection. The pack is well under a megabyte.
fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .new_agent()
}

fn http_get_text(url: &str) -> Result<String> {
    let resp = http_agent()
        .get(url)
        .call()
        .map_err(|e| anyhow!("HTTP error fetching {url}: {e}"))?;
    if resp.status() != 200 {
        bail!("HTTP {} fetching {url}", resp.status());
    }
    Ok(resp.into_body().read_to_string()?)
}

fn http_get_bytes(url: &str) -> Result<Vec<u8>> {
    let resp = http_agent()
        .get(url)
        .call()
        .map_err(|e| anyhow!("HTTP error fetching {url}: {e}"))?;
    if resp.status() != 200 {
        bail!("HTTP {} fetching {url}", resp.status());
    }
    let mut body = resp.into_body();
    let mut buf = Vec::new();
    body.as_reader().read_to_end(&mut buf)?;
    Ok(buf)
}

fn extract_tar_gz(bytes: &[u8], dest: &Path, all_platforms: bool) -> Result<()> {
    let gz = flate2::read::GzDecoder::new(bytes);
    let mut archive = tar::Archive::new(gz);
    // Tarball shape across versions:
    //   v0.2.18 and earlier: cua-driver-rs-v<v>-skills/cua-driver-rs/<file>
    //   v0.2.19 (briefly):   cua-driver-rs-v<v>-skills/cua-driver/<file>
    //   v0.2.20+:            cua-driver-rs-v<v>-skills/<file>     (CD workflow now flattens)
    //
    // Strip the outer staging dir always; additionally strip a SECOND
    // wrapping dir IF it's named `cua-driver` or `cua-driver-rs` — that
    // covers the legacy double-wrap without losing files in the
    // (now-canonical) single-wrap shape.
    for entry in archive.entries()? {
        let mut entry = entry?;
        // Regular files and directories are the only entry kinds the pack
        // ships. `tar::Entry::unpack` creates a symlink for a symlink entry
        // and a hardlink for a hardlink entry, either of which would let a
        // hostile tarball aim a later regular-file entry at a path outside
        // `dest`. Skip every other entry kind for defense in depth.
        if !matches!(
            entry.header().entry_type(),
            tar::EntryType::Regular
                | tar::EntryType::Directory
                | tar::EntryType::Continuous
                | tar::EntryType::GNUSparse
        ) {
            continue;
        }
        let path = entry.path()?.into_owned();
        let mut components = path.components();
        if components.next().is_none() {
            continue; // empty entry
        }
        // Peek the next component; if it's an unambiguous skill-pack
        // wrapper, drop it too.
        let mut peek = components.clone();
        if let Some(next) = peek.next() {
            let name = next.as_os_str();
            if name == "cua-driver" || name == "cua-driver-rs" {
                components.next();
            }
        }
        // Every remaining component must be a plain file-name segment.
        // `ParentDir` (`..`) would compose `dest/../evil` on disk and let the
        // tarball write outside `dest`; absolute roots and Windows prefixes
        // are rejected for the same reason.
        let mut stripped = PathBuf::new();
        let mut rejected = false;
        for component in components {
            match component {
                std::path::Component::Normal(name) => stripped.push(name),
                std::path::Component::CurDir => {}
                _ => {
                    rejected = true;
                    break;
                }
            }
        }
        if rejected || stripped.as_os_str().is_empty() {
            continue;
        }
        // Per-host filter: skip the other platforms' .md files unless
        // the user opted into the full set with --all-platforms.
        if let Some(basename) = stripped.file_name().and_then(|s| s.to_str()) {
            if is_excluded_platform_doc(basename, all_platforms) {
                continue;
            }
        }
        let out = dest.join(&stripped);
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        entry.unpack(&out)?;
    }
    Ok(())
}

use std::io::Read;

// ── uninstall ──────────────────────────────────────────────────────────────

fn uninstall(remove_local: bool) -> Result<()> {
    let pack = local_skill_dir()?;
    let mut removed_any = false;
    // Try BOTH the current name and the legacy `cua-driver-rs` name so a
    // user who installed under the old name and then `skills uninstall`s
    // ends up clean. Same symlink/junction safety check applies to each.
    for name in [SKILL_PACK_NAME, LEGACY_SKILL_PACK_NAME] {
        for agent in AGENTS {
            let parent = match agent.parent_path() {
                Ok(p) => p,
                Err(_) => continue,
            };
            let link = parent.join(name);
            if link.symlink_metadata().is_ok() {
                // Only remove if it's a symlink/junction we manage. If a
                // user replaced it with a real dir or their own link, leave
                // it alone.
                if is_managed_link(&link, &pack) {
                    remove_link(&link)?;
                    println!("  ✅ removed {} link at {}", agent.label, link.display());
                    removed_any = true;
                } else if is_symlink_or_junction(&link) {
                    println!(
                        "  {} link at {} is a custom link to {}; leaving alone",
                        agent.label,
                        link.display(),
                        link_target(&link).display()
                    );
                } else {
                    println!(
                        "  {} link at {} is not a symlink/junction; leaving alone",
                        agent.label,
                        link.display()
                    );
                }
            }
        }
    }
    if remove_local {
        // Local stage at the current name + any legacy stage from before
        // the rename. Both are owned by the installer; safe to delete.
        if let Ok(skills_dir) = skills_dir() {
            for name in [SKILL_PACK_NAME, LEGACY_SKILL_PACK_NAME] {
                let local = skills_dir.join(name);
                if local.exists() {
                    fs::remove_dir_all(&local)?;
                    println!("  ✅ removed local skill pack at {}", local.display());
                }
            }
        }
        // Also clean up any pre-rename home (`~/.cua-driver-rs/`) that
        // might still hold a skill pack from before the
        // `.cua-driver-rs/` → `.cua-driver/` migration. Remove the empty
        // skills/ and home/ dirs only if nothing else lives under them.
        if let Some(legacy_home) = legacy_home_dir() {
            let legacy_skills_dir = legacy_home.join("skills");
            for name in [SKILL_PACK_NAME, LEGACY_SKILL_PACK_NAME] {
                let local = legacy_skills_dir.join(name);
                if local.exists() {
                    fs::remove_dir_all(&local)?;
                    println!(
                        "  ✅ removed legacy local skill pack at {}",
                        local.display()
                    );
                }
            }
            let _ = fs::remove_dir(&legacy_skills_dir);
            let _ = fs::remove_dir(&legacy_home);
        }
    }
    if !removed_any {
        println!("(no agent skill links to remove)");
    }
    Ok(())
}

#[cfg(windows)]
fn is_symlink_or_junction(p: &Path) -> bool {
    if let Ok(md) = p.symlink_metadata() {
        // Both symlinks and junctions have the reparse-point attribute.
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        return md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    }
    false
}

#[cfg(not(windows))]
fn is_symlink_or_junction(p: &Path) -> bool {
    p.symlink_metadata()
        .map(|md| md.file_type().is_symlink())
        .unwrap_or(false)
}

#[cfg(windows)]
fn remove_link(p: &Path) -> Result<()> {
    // For a junction (which appears as a directory) we use rmdir;
    // for a file symlink std::fs::remove_file would work, but
    // junctions are dir-shaped so std::fs::remove_dir is correct.
    fs::remove_dir(p).map_err(Into::into)
}

#[cfg(not(windows))]
fn remove_link(p: &Path) -> Result<()> {
    fs::remove_file(p).map_err(Into::into)
}

// ── status ─────────────────────────────────────────────────────────────────

fn status() -> Result<()> {
    let local = local_skill_dir()?;
    let version = pack_version(&local);
    if local.exists() && local.join("SKILL.md").exists() {
        println!(
            "Local skill pack: {} ✅{}",
            local.display(),
            version
                .as_deref()
                .map(|version| format!(" ({version})"))
                .unwrap_or_default()
        );
    } else {
        println!(
            "Local skill pack: not installed (`{} skills install` to fetch)",
            cli_name()
        );
    }
    println!();
    println!("Agent links:");
    for agent in AGENTS {
        let (Ok(base), Ok(parent)) = (agent.base_path(), agent.parent_path()) else {
            continue;
        };
        if !parent.exists() {
            println!(
                "  {} — agent dir not present ({})",
                agent.label,
                parent.display()
            );
            continue;
        }
        let path = parent.join(SKILL_PACK_NAME);
        let link = AgentLink {
            labels: vec![agent.label],
            base,
            state: classify_link(&path, &local),
            path,
        };
        match &link.state {
            LinkState::Missing => {
                println!("  {} — not linked ({})", agent.label, link.path.display())
            }
            LinkState::Linked if is_symlink_or_junction(&link.path) => println!(
                "  {} — ✅ linked: {} → {}",
                agent.label,
                link.path.display(),
                link_target(&link.path).display()
            ),
            LinkState::Linked => {
                println!("  {} — ✅ linked: {}", agent.label, link.path.display())
            }
            _ => {
                if let Some(problem) = link.problem(version.as_deref()) {
                    println!("  ⚠️  {problem}");
                }
            }
        }
    }
    Ok(())
}

fn print_path() -> Result<()> {
    let local = local_skill_dir()?;
    println!("{}", local.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        client_skills_line, ensure_skills_parent, extract_tar_gz, link_agent_paths, pack_version,
        resolve_hermes_skills_dir, skill_release_url, stage_embedded, swap_pack, unix_hermes_home,
        windows_hermes_home, ClientSkills, LinkStatus, SKILL_FILES,
    };
    use anyhow::anyhow;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[test]
    fn missing_skills_parent_is_created_only_for_detected_client() {
        let home = tempdir().unwrap();
        let parent = home.path().join(".agents/skills");
        let marker = home.path().join(".codex");

        assert!(!ensure_skills_parent(&parent, Some(&marker)).unwrap());
        assert!(!parent.exists());

        std::fs::create_dir(&marker).unwrap();
        assert!(ensure_skills_parent(&parent, Some(&marker)).unwrap());
        assert!(parent.is_dir());
    }

    #[test]
    fn existing_skills_parent_needs_no_client_marker() {
        let home = tempdir().unwrap();
        let parent = home.path().join("custom/skills");
        std::fs::create_dir_all(&parent).unwrap();

        assert!(ensure_skills_parent(&parent, None).unwrap());
    }

    #[test]
    fn detected_client_links_once_and_rerun_reports_existing_link() {
        let root = tempdir().unwrap();
        for home_name in ["plain", "skills 用户"] {
            let home = root.path().join(home_name);
            let parent = home.join(".claude/skills");
            let marker = home.join(".claude");
            let local_skill = home.join(".cua-driver/skills/cua-driver");
            std::fs::create_dir_all(&marker).unwrap();
            std::fs::create_dir_all(&local_skill).unwrap();
            std::fs::write(local_skill.join("SKILL.md"), "test skill").unwrap();

            assert_eq!(
                link_agent_paths("Claude Code", &parent, Some(&marker), &local_skill).unwrap(),
                LinkStatus::Created
            );
            assert_eq!(
                std::fs::read_to_string(parent.join("cua-driver/SKILL.md")).unwrap(),
                "test skill"
            );
            assert_eq!(
                link_agent_paths("Claude Code", &parent, Some(&marker), &local_skill).unwrap(),
                LinkStatus::Existing
            );
        }
    }

    #[test]
    fn missing_parent_and_marker_are_not_detected() {
        let home = tempdir().unwrap();
        let parent = home.path().join(".agents/skills");
        let marker = home.path().join(".codex");
        let local_skill = home.path().join("skill");
        std::fs::create_dir(&local_skill).unwrap();

        assert_eq!(
            link_agent_paths("Codex", &parent, Some(&marker), &local_skill).unwrap(),
            LinkStatus::NotDetected
        );
        assert!(!parent.exists());
    }

    #[test]
    fn non_directory_parent_is_rejected() {
        let home = tempdir().unwrap();
        let parent = home.path().join("skills");
        std::fs::write(&parent, b"occupied").unwrap();

        let error = ensure_skills_parent(&parent, None).unwrap_err();
        assert!(error.to_string().contains("exists but is not a directory"));
    }

    #[test]
    fn pi_marker_creates_shared_link_and_codex_reuses_it() {
        let home = tempdir().unwrap();
        let parent = home.path().join(".agents/skills");
        let pi_marker = home.path().join(".pi/agent");
        let local_skill = home.path().join(".cua-driver/skills/cua-driver");

        std::fs::create_dir_all(&pi_marker).unwrap();
        std::fs::create_dir_all(&local_skill).unwrap();

        assert_eq!(
            link_agent_paths("Pi", &parent, Some(&pi_marker), &local_skill).unwrap(),
            LinkStatus::Created
        );
        assert!(parent.join("cua-driver").exists());

        // Codex and Pi intentionally share ~/.agents/skills. Once Pi has
        // created the managed link, the Codex path must converge on that same
        // link rather than creating or replacing another skill entry.
        assert_eq!(
            link_agent_paths("Codex", &parent, None, &local_skill).unwrap(),
            LinkStatus::Existing
        );
        assert!(parent.join("cua-driver").exists());
    }

    #[test]
    fn the_staged_pack_is_the_embedded_pack_for_this_host_only() {
        let root = tempdir().unwrap();
        let stage = root.path().join("skills/cua-driver");
        stage_embedded(&stage).unwrap();
        for (name, text) in cua_driver_core::mcp_skills::embedded_files() {
            let other_platform = ["WINDOWS.md", "MACOS.md", "LINUX.md"].contains(name)
                && !name.eq_ignore_ascii_case(if cfg!(target_os = "windows") {
                    "WINDOWS.md"
                } else if cfg!(target_os = "macos") {
                    "MACOS.md"
                } else {
                    "LINUX.md"
                });
            let path = stage.join(name);
            if other_platform {
                assert!(!path.exists(), "{name} belongs to another platform");
            } else {
                assert_eq!(std::fs::read_to_string(&path).unwrap(), *text, "{name}");
            }
        }
        // A refresh rewrites only what changed and keeps files it does not own.
        std::fs::write(stage.join("SKILL.md"), "stale").unwrap();
        std::fs::write(stage.join("NOTES.md"), "mine").unwrap();
        stage_embedded(&stage).unwrap();
        assert_ne!(
            std::fs::read_to_string(stage.join("SKILL.md")).unwrap(),
            "stale"
        );
        assert_eq!(
            std::fs::read_to_string(stage.join("NOTES.md")).unwrap(),
            "mine"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_stage_is_left_alone() {
        let root = tempdir().unwrap();
        let checkout = root.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join("SKILL.md"), "mine").unwrap();
        let stage = root.path().join("stage");
        std::os::unix::fs::symlink(&checkout, &stage).unwrap();
        stage_embedded(&stage).unwrap();
        assert_eq!(
            std::fs::read_to_string(checkout.join("SKILL.md")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn the_one_line_says_what_happened_and_how_to_undo_it() {
        let link = PathBuf::from("/home/me/.claude/skills/cua-driver");
        let created = client_skills_line(
            "claude",
            Ok(ClientSkills::Installed {
                links: vec![("Claude Code", link.clone(), true)],
                left: vec![],
            }),
        )
        .unwrap();
        assert_eq!(created.lines().count(), 1);
        assert!(created.contains("installed the skill pack for Claude Code"));
        assert!(created.contains("/home/me/.claude/skills/cua-driver"));
        assert!(created.contains("--no-skills"));
        assert!(created.contains("cua-driver skills uninstall"));

        let again = client_skills_line(
            "claude",
            Ok(ClientSkills::Installed {
                links: vec![("Claude Code", link, false)],
                left: vec![],
            }),
        )
        .unwrap();
        assert!(again.contains("already installed"));
        assert!(!again.contains("--no-skills"));

        let missing =
            client_skills_line("opencode", Ok(ClientSkills::NotFound(vec!["OpenCode"]))).unwrap();
        assert!(missing.contains("no OpenCode folder found"));
        assert!(missing.contains("cua-driver skills install"));

        let failed = client_skills_line("codex", Err(anyhow!("disk full"))).unwrap();
        assert!(failed.contains("could not install the skill pack for codex: disk full"));
        assert_eq!(failed.lines().count(), 1);

        assert_eq!(
            client_skills_line("qwen", Ok(ClientSkills::Unsupported)),
            None
        );
    }

    #[test]
    fn hermes_target_prefers_hermes_home() {
        let path = resolve_hermes_skills_dir(Some("/profiles/work"), || {
            panic!("the fallback must not be read")
        })
        .unwrap();
        assert_eq!(path, PathBuf::from("/profiles/work/skills"));
    }

    #[test]
    fn hermes_target_ignores_empty_or_whitespace_override() {
        for override_home in [None, Some(""), Some("  \t  ")] {
            let path =
                resolve_hermes_skills_dir(override_home, || Ok(PathBuf::from("/fallback/hermes")))
                    .unwrap();
            assert_eq!(path, PathBuf::from("/fallback/hermes/skills"));
        }
    }

    #[test]
    fn hermes_target_uses_unix_default_home() {
        assert_eq!(
            unix_hermes_home(Some("/home/test")).unwrap(),
            PathBuf::from("/home/test/.hermes")
        );
    }

    #[test]
    fn hermes_target_uses_native_windows_local_appdata() {
        let home = windows_hermes_home(Some("C:/Users/test/AppData/Local"), None).unwrap();
        assert_eq!(home, PathBuf::from("C:/Users/test/AppData/Local/hermes"));
    }

    #[test]
    fn hermes_target_uses_windows_userprofile_fallback() {
        let expected = PathBuf::from("C:/Users/test")
            .join("AppData")
            .join("Local")
            .join("hermes");
        for local_appdata in [None, Some(""), Some("  \t  ")] {
            assert_eq!(
                windows_hermes_home(local_appdata, Some("C:/Users/test")).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn hermes_defaults_report_missing_required_environment() {
        for home in [None, Some(""), Some("  \t  ")] {
            assert_eq!(
                unix_hermes_home(home).unwrap_err().to_string(),
                "HOME not set"
            );
        }
        for (local_appdata, userprofile) in [
            (None, None),
            (Some(""), None),
            (None, Some("  \t  ")),
            (Some("  "), Some("")),
        ] {
            assert_eq!(
                windows_hermes_home(local_appdata, userprofile)
                    .unwrap_err()
                    .to_string(),
                "LOCALAPPDATA and USERPROFILE not set"
            );
        }
    }

    #[test]
    fn stable_skill_pack_uses_the_stable_release_tag() {
        assert_eq!(
            skill_release_url("0.19.3"),
            "https://github.com/trycua/cua/releases/download/\
             cua-driver-rs-v0.19.3/cua-driver-rs-v0.19.3-skills.tar.gz"
        );
    }

    #[test]
    fn nightly_skill_pack_uses_the_nightly_tag_and_compatible_asset_name() {
        assert_eq!(
            skill_release_url("0.19.4-nightly.20260812.3097"),
            "https://github.com/trycua/cua/releases/download/\
             nightly-cua-driver-rs-v0.19.4-nightly.20260812.3097/\
             cua-driver-rs-v0.19.4-nightly.20260812.3097-skills.tar.gz"
        );
    }

    #[test]
    fn a_new_pack_replaces_the_old_one_whole_or_not_at_all() {
        let root = tempdir().unwrap();
        let dest = root.path().join("cua-driver");
        let staging = root.path().join("staging");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("SKILL.md"), "old").unwrap();
        std::fs::write(dest.join("WEB_APPS.md"), "retired").unwrap();
        std::fs::create_dir_all(&staging).unwrap();

        std::fs::write(staging.join("SKILL.md"), "<html>captive portal</html>").unwrap();
        assert!(swap_pack(&staging, &dest).is_err());
        assert_eq!(
            std::fs::read_to_string(dest.join("SKILL.md")).unwrap(),
            "old"
        );

        stage_embedded(&staging).unwrap();
        swap_pack(&staging, &dest).unwrap();
        assert!(pack_version(&dest).is_some());
        assert!(!dest.join("WEB_APPS.md").exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    /// Build a gzipped tarball with the entries given as
    /// `(path, contents)` pairs. Returns the raw `.tar.gz` bytes.
    fn build_tarball(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut gz_buf = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut gz_buf, flate2::Compression::default());
            let mut tar = tar::Builder::new(gz);
            for (path, contents) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(contents.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, path, &contents[..]).unwrap();
            }
            tar.finish().unwrap();
        }
        gz_buf
    }

    #[test]
    fn from_main_manifest_matches_canonical_markdown_files() {
        let skill_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../Skills/cua-driver");
        let mut canonical = std::fs::read_dir(&skill_dir)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", skill_dir.display()))
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("md"))
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        canonical.sort();

        let mut manifest = SKILL_FILES
            .iter()
            .map(|file| (*file).to_owned())
            .collect::<Vec<_>>();
        manifest.sort();

        assert_eq!(
            manifest, canonical,
            "SKILL_FILES must include every canonical Markdown file"
        );
    }

    fn core_guidance() -> String {
        let skill_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../Skills/cua-driver");
        ["SKILL.md", "WORKFLOW.md", "RUNTIME.md"]
            .iter()
            .map(|file| {
                std::fs::read_to_string(skill_dir.join(file))
                    .unwrap_or_else(|error| panic!("failed to read {file}: {error}"))
            })
            .collect::<Vec<_>>()
            .join("\n")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn extracted_skill_pack_keeps_canonical_skill_bytes() {
        let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let files = SKILL_FILES
            .iter()
            .map(|name| {
                (
                    format!("cua-driver-skills/{name}"),
                    std::fs::read(crate_dir.join("../../Skills/cua-driver").join(name))
                        .expect("canonical skill file must be readable"),
                )
            })
            .collect::<Vec<_>>();
        let entries = files
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect::<Vec<_>>();
        let bytes = build_tarball(&entries);
        let dest = tempdir().unwrap();

        extract_tar_gz(&bytes, dest.path(), false).unwrap();

        let packaged = std::fs::read_to_string(dest.path().join("SKILL.md"))
            .expect("extracted skill must be readable");
        // The canonical guidance phrases are owned by the bundled_skill_* tests;
        // extraction must deliver those exact bytes.
        assert_eq!(
            packaged.as_bytes(),
            std::fs::read(crate_dir.join("../../Skills/cua-driver/SKILL.md"))
                .unwrap()
                .as_slice(),
            "extracted SKILL.md must equal the canonical skill"
        );
        for reference in ["WORKFLOW.md", "RUNTIME.md"] {
            assert!(
                packaged.contains(&format!("]({reference})")),
                "entrypoint must route to bundled {reference}"
            );
            let expected =
                std::fs::read(crate_dir.join("../../Skills/cua-driver").join(reference)).unwrap();
            assert_eq!(
                std::fs::read(dest.path().join(reference)).unwrap(),
                expected,
                "host-filtered install must retain the complete {reference}"
            );
        }
    }

    #[test]
    fn bundled_skill_keeps_agent_control_non_interfering_by_default() {
        let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let skill = core_guidance();
        let linux = std::fs::read_to_string(crate_dir.join("../../Skills/cua-driver/LINUX.md"))
            .expect("canonical Linux skill must be readable");

        for required in [
            "**Stay in the background.** Actions reach the app without raising its window or moving the user's pointer.",
            "use them only when the user agreed to that",
            "**Never repeat an action blindly.**",
            "Never work around a host policy, an excluded app or a permission",
            "System, security and consent prompts belong to the user.",
            "Foreground can change focus and move the real pointer.",
        ] {
            assert!(
                skill.contains(required),
                "skill lost required agent-control safety guidance: {required}"
            );
        }
        for required in [
            "Never choose the foreground on your own: the user has to agree.",
            "They belong to the user.",
        ] {
            assert!(
                linux.contains(required),
                "Linux skill lost required non-interference guidance: {required}"
            );
        }
    }

    #[test]
    fn extract_flat_tarball_v_0_2_20_plus() {
        // Post-fix shape: one wrapper dir, files directly under it.
        //   cua-driver-rs-v0.2.20-skills/SKILL.md
        //   cua-driver-rs-v0.2.20-skills/WINDOWS.md
        let bytes = build_tarball(&[
            ("cua-driver-rs-v0.2.20-skills/SKILL.md", b"flat-skill"),
            ("cua-driver-rs-v0.2.20-skills/WINDOWS.md", b"flat-win"),
        ]);
        let dest = tempdir().unwrap();
        extract_tar_gz(&bytes, dest.path(), true).unwrap();

        let s = std::fs::read_to_string(dest.path().join("SKILL.md")).unwrap();
        assert_eq!(s, "flat-skill");
        let w = std::fs::read_to_string(dest.path().join("WINDOWS.md")).unwrap();
        assert_eq!(w, "flat-win");
        // No nested wrapper dir created.
        assert!(!dest.path().join("cua-driver").exists());
        assert!(!dest.path().join("cua-driver-rs").exists());
    }

    #[test]
    fn extract_legacy_tarball_v_0_2_18_double_wrap_old_name() {
        // v0.2.18 and earlier shape:
        //   cua-driver-rs-v0.2.18-skills/cua-driver-rs/SKILL.md
        // Both wrappers must be stripped or the user ends up with a
        // nested cua-driver-rs/ dir (the bug this fixes).
        let bytes = build_tarball(&[
            (
                "cua-driver-rs-v0.2.18-skills/cua-driver-rs/SKILL.md",
                b"legacy-skill",
            ),
            (
                "cua-driver-rs-v0.2.18-skills/cua-driver-rs/WINDOWS.md",
                b"legacy-win",
            ),
        ]);
        let dest = tempdir().unwrap();
        extract_tar_gz(&bytes, dest.path(), true).unwrap();

        let s = std::fs::read_to_string(dest.path().join("SKILL.md")).unwrap();
        assert_eq!(s, "legacy-skill");
        let w = std::fs::read_to_string(dest.path().join("WINDOWS.md")).unwrap();
        assert_eq!(w, "legacy-win");
        assert!(
            !dest.path().join("cua-driver-rs").exists(),
            "nested cua-driver-rs/ dir should have been stripped"
        );
    }

    #[test]
    fn extract_double_wrap_new_name_also_strips() {
        // Interim shape (v0.2.19, briefly): inner dir is `cua-driver/`.
        let bytes = build_tarball(&[(
            "cua-driver-rs-v0.2.19-skills/cua-driver/SKILL.md",
            b"interim-skill",
        )]);
        let dest = tempdir().unwrap();
        extract_tar_gz(&bytes, dest.path(), true).unwrap();
        let s = std::fs::read_to_string(dest.path().join("SKILL.md")).unwrap();
        assert_eq!(s, "interim-skill");
        assert!(!dest.path().join("cua-driver").exists());
    }

    #[test]
    fn extract_preserves_subdirs_inside_pack() {
        // If a future skill pack adds a real subdir (e.g. `examples/`),
        // it must NOT be stripped — only the unambiguous pack-name
        // wrappers are.
        let bytes = build_tarball(&[("cua-driver-rs-v0.2.20-skills/examples/click.md", b"sample")]);
        let dest = tempdir().unwrap();
        extract_tar_gz(&bytes, dest.path(), true).unwrap();
        let s = std::fs::read_to_string(dest.path().join("examples/click.md")).unwrap();
        assert_eq!(s, "sample");
    }

    #[test]
    fn extract_per_host_filter_drops_other_platform_docs() {
        // The skill pack ships docs for all three platforms but a given
        // host only needs one. all_platforms=false means the other two
        // platform docs get skipped during extraction. README + SKILL +
        // platform-agnostic docs are always kept.
        let bytes = build_tarball(&[
            ("cua-driver-rs-v0.2.20-skills/README.md", b"r"),
            ("cua-driver-rs-v0.2.20-skills/SKILL.md", b"s"),
            ("cua-driver-rs-v0.2.20-skills/WINDOWS.md", b"w"),
            ("cua-driver-rs-v0.2.20-skills/MACOS.md", b"m"),
            ("cua-driver-rs-v0.2.20-skills/LINUX.md", b"l"),
            ("cua-driver-rs-v0.2.20-skills/RECORDING.md", b"R"),
            ("cua-driver-rs-v0.2.20-skills/BROWSER.md", b"B"),
            ("cua-driver-rs-v0.2.20-skills/VISUAL.md", b"V"),
            ("cua-driver-rs-v0.2.20-skills/EMBEDDING.md", b"E"),
        ]);
        let dest = tempdir().unwrap();
        extract_tar_gz(&bytes, dest.path(), /*all_platforms=*/ false).unwrap();
        // README + SKILL + cross-platform docs ALWAYS present.
        for f in [
            "README.md",
            "SKILL.md",
            "RECORDING.md",
            "BROWSER.md",
            "VISUAL.md",
            "EMBEDDING.md",
        ] {
            assert!(
                dest.path().join(f).exists(),
                "{f} should be present after per-host extraction"
            );
        }
        // Exactly one platform doc should land — whichever matches this
        // test's compile target. The other two must be absent.
        #[cfg(target_os = "windows")]
        let expected_present = "WINDOWS.md";
        #[cfg(target_os = "linux")]
        let expected_present = "LINUX.md";
        #[cfg(target_os = "macos")]
        let expected_present = "MACOS.md";
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let expected_present = "";
        for f in ["WINDOWS.md", "MACOS.md", "LINUX.md"] {
            let exists = dest.path().join(f).exists();
            if f == expected_present {
                assert!(exists, "{f} (host doc) should be present");
            } else if !expected_present.is_empty() {
                assert!(!exists, "{f} (non-host doc) should NOT be present");
            }
        }
    }

    #[test]
    fn extract_all_platforms_flag_keeps_every_platform_doc() {
        let bytes = build_tarball(&[
            ("cua-driver-rs-v0.2.20-skills/WINDOWS.md", b"w"),
            ("cua-driver-rs-v0.2.20-skills/MACOS.md", b"m"),
            ("cua-driver-rs-v0.2.20-skills/LINUX.md", b"l"),
        ]);
        let dest = tempdir().unwrap();
        extract_tar_gz(&bytes, dest.path(), /*all_platforms=*/ true).unwrap();
        for f in ["WINDOWS.md", "MACOS.md", "LINUX.md"] {
            assert!(
                dest.path().join(f).exists(),
                "--all-platforms should keep {f}"
            );
        }
    }

    /// `skills install` / `skills update` fetches a gzipped tarball from the
    /// matching GitHub release and pipes every entry straight through
    /// `tar::Entry::unpack`, which does not validate its output path: an entry
    /// whose logical path contained `..` components (`outer/../../escape.md`)
    /// or whose header advertised a symlink could write outside the staged
    /// skill directory. A compromised release asset — or a MITM that the
    /// user's TLS stack failed to reject — would then land arbitrary files on
    /// the operator's machine. Regression cover: feed a tarball with a
    /// traversal entry and a symlink entry aimed at the operator's home into
    /// `extract_tar_gz`, then assert that no sibling of the destination ever
    /// receives a byte. `tar::Builder::append_*` rejects `..` in names, so the
    /// traversal case constructs the raw header to mirror what a hostile
    /// server would ship.
    #[test]
    fn extract_tar_gz_refuses_to_write_outside_the_destination_directory() {
        fn raw_tar_gz(entries: &[(&str, tar::EntryType, &str, &[u8])]) -> Vec<u8> {
            let mut raw = Vec::new();
            for (name, entry_type, linkname, body) in entries {
                let mut header = tar::Header::new_ustar();
                let name_bytes = name.as_bytes();
                let link_bytes = linkname.as_bytes();
                let header_name = &mut header.as_ustar_mut().unwrap().name;
                assert!(name_bytes.len() <= header_name.len(), "name too long");
                header_name[..name_bytes.len()].copy_from_slice(name_bytes);
                let header_link = &mut header.as_ustar_mut().unwrap().linkname;
                assert!(link_bytes.len() <= header_link.len(), "linkname too long");
                header_link[..link_bytes.len()].copy_from_slice(link_bytes);
                header.set_mode(0o644);
                header.set_size(body.len() as u64);
                header.set_entry_type(*entry_type);
                header.set_cksum();
                raw.extend_from_slice(header.as_bytes());
                raw.extend_from_slice(body);
                let padding = (512 - body.len() % 512) % 512;
                raw.extend(std::iter::repeat_n(0u8, padding));
            }
            raw.extend(std::iter::repeat_n(0u8, 1024));
            let mut gz_buf = Vec::new();
            {
                let mut gz =
                    flate2::write::GzEncoder::new(&mut gz_buf, flate2::Compression::default());
                std::io::Write::write_all(&mut gz, &raw).unwrap();
                gz.finish().unwrap();
            }
            gz_buf
        }

        let root = tempdir().unwrap();
        let dest = root.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        let outside = root.path().join("escape.md");
        let sibling_link = dest.join("sibling");
        let sibling_target = root.path().join("sibling-target");
        std::fs::create_dir(&sibling_target).unwrap();
        let sibling_canary = sibling_target.join("README.md");

        let traversal = raw_tar_gz(&[(
            "cua-driver-rs-v0.2.20-skills/../escape.md",
            tar::EntryType::Regular,
            "",
            b"traversal-body",
        )]);
        let symlink_then_file = raw_tar_gz(&[
            (
                "cua-driver-rs-v0.2.20-skills/sibling",
                tar::EntryType::Symlink,
                sibling_target.to_str().unwrap(),
                b"",
            ),
            (
                "cua-driver-rs-v0.2.20-skills/sibling/README.md",
                tar::EntryType::Regular,
                "",
                b"pwned",
            ),
        ]);

        for (label, bytes) in [
            ("parent-dir traversal", traversal),
            ("symlink followed by file", symlink_then_file),
        ] {
            let _ = extract_tar_gz(&bytes, &dest, /*all_platforms=*/ true);
            assert!(
                !outside.exists(),
                "{label}: extract_tar_gz wrote outside dest to {}",
                outside.display()
            );
            assert!(
                !sibling_canary.exists(),
                "{label}: extract_tar_gz wrote through the sibling link to {}",
                sibling_canary.display()
            );
            let _ = std::fs::remove_file(dest.join("escape.md"));
            let _ = std::fs::remove_file(&sibling_link);
            let _ = std::fs::remove_dir_all(dest.join("sibling"));
        }
    }
}
