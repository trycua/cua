//! Running `git` for the cache: always unauthenticated, never interactive,
//! never reading the user's own git configuration, credentials or `~/.netrc`,
//! and never running a program a repository or its configuration names.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

use crate::store;

/// What a git run produced.
#[derive(Debug)]
pub struct Run {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// A git run that did not produce a result.
#[derive(Debug)]
pub enum GitError {
    /// No `git` on this machine.
    Missing,
    /// It did not finish in time (and was stopped).
    TimedOut,
    /// It could not be started.
    Spawn(String),
}

/// The `git` binary: `CUA_REPO_CACHE_GIT`, else the first on `PATH`.
pub fn binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CUA_REPO_CACHE_GIT").filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
}

/// Settings that name a program git would run (or a file that names one),
/// each set to nothing. Given on the command line, they win over what any
/// configuration file says, a repository's own included.
const NO_PROGRAMS: [&str; 14] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.sshCommand=false",
    "core.gitProxy=",
    "core.askPass=",
    "core.pager=cat",
    "core.attributesFile=/dev/null",
    // Run by a shell with a path after it: a command that ignores it.
    "core.alternateRefsCommand=true",
    "credential.helper=",
    "filter.lfs.process=",
    "filter.lfs.smudge=",
    "filter.lfs.clean=",
    "filter.lfs.required=false",
    "diff.external=",
];

/// A `git` command that cannot use anything of the user's: a home with
/// nothing in it (so no `~/.netrc`, no credential helper, no config), no
/// system config, no prompts, `https` only, and a redirect followed only
/// from the first request. It runs no hook, filter, credential helper or
/// other program that configuration can name ([`NO_PROGRAMS`]).
pub fn command(bin: &Path, home: &Path, allow: &str) -> Command {
    let mut c = Command::new(bin);
    c.env_clear();
    for k in [
        "PATH",
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "GIT_SSL_CAINFO",
        "GIT_SSL_CAPATH",
        "TMPDIR",
    ] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    c.env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "true")
        .env("SSH_ASKPASS", "true")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_PAGER", "cat")
        // Every git writes a mirror [`MIRROR_CONFIG`] describes.
        .env("GIT_DEFAULT_REF_FORMAT", "files")
        .env("GIT_ALLOW_PROTOCOL", allow.replace(',', ":"))
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.file.allow=never",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "http.followRedirects=initial",
            "-c",
            "http.lowSpeedLimit=1000",
            "-c",
            "http.lowSpeedTime=30",
            "-c",
            "gc.auto=0",
        ])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    for s in NO_PROGRAMS {
        c.args(["-c", s]);
    }
    for p in allow.split(',') {
        c.arg("-c").arg(format!("protocol.{p}.allow=always"));
    }
    c
}

/// A mirror's whole configuration: a bare repository that keeps what it
/// fetches as packs (a Space copies packs, never loose objects). The refs a
/// refresh fetches are on its command line.
const MIRROR_CONFIG: &str = "# Written by the Cua daemon.\n\
    [core]\n\trepositoryformatversion = 0\n\tbare = true\n\
    [transfer]\n\tunpackLimit = 1\n\
    [fetch]\n\tunpackLimit = 1\n\
    [gc]\n\tauto = 0\n";

/// What a mirror never has: each would add configuration, objects or a
/// program from somewhere else to a git run in it.
const NOT_IN_A_MIRROR: [&str; 6] = [
    "hooks",
    "config.worktree",
    "commondir",
    "info/attributes",
    "objects/info/alternates",
    "objects/info/http-alternates",
];

/// A [`command`] in the mirror `dir`, which it is told rather than left to
/// find (git would look in the parent directories too). The mirror gets
/// [`MIRROR_CONFIG`] and loses [`NOT_IN_A_MIRROR`] first, so what was in it
/// decides nothing about what runs.
pub fn in_mirror(bin: &Path, home: &Path, allow: &str, dir: &Path) -> std::io::Result<Command> {
    for name in NOT_IN_A_MIRROR {
        store::remove_any(&dir.join(name))?;
    }
    let config = dir.join("config");
    let ours = std::fs::symlink_metadata(&config).is_ok_and(|m| m.is_file())
        && std::fs::read(&config).is_ok_and(|t| t == MIRROR_CONFIG.as_bytes());
    if !ours {
        store::remove_any(&config)?;
        store::write_atomic(&config, MIRROR_CONFIG.as_bytes())?;
    }
    let mut c = command(bin, home, allow);
    c.current_dir(dir).arg("--git-dir").arg(dir);
    Ok(c)
}

/// Runs `cmd` to the end within `limit`.
pub async fn run(mut cmd: Command, limit: Duration) -> Result<Run, GitError> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            GitError::Missing
        } else {
            GitError::Spawn(e.to_string())
        }
    })?;
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(Ok(o)) => Ok(Run {
            ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }),
        Ok(Err(e)) => Err(GitError::Spawn(e.to_string())),
        // `kill_on_drop` stops it.
        Err(_) => Err(GitError::TimedOut),
    }
}
