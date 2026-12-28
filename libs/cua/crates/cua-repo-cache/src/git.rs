//! Running `git` for the cache: always unauthenticated, never interactive,
//! never reading the user's own git configuration, credentials or `~/.netrc`,
//! and never running a program a repository or its configuration names.

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};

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
    /// It printed more than anything the cache asks for (and was stopped).
    TooMuchOutput,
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
/// system config, no prompts, `https` only, and no redirect followed (see
/// [`FIRST_REDIRECT`]). It runs no hook, filter, credential helper or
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
            "http.followRedirects=false",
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

/// Lets a [`command`] follow a redirect of its first request, which it then
/// names on standard error. Only for asking what a remote has: where it leads
/// is checked before anything is downloaded from there.
pub const FIRST_REDIRECT: [&str; 2] = ["-c", "http.followRedirects=initial"];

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

/// A running git with everything it started: git downloads and unpacks in
/// processes of its own, which outlive a git that is killed alone. They are
/// one process group, stopped as a whole when this is dropped.
pub struct Running(Child);

impl Running {
    pub fn spawn(cmd: &mut Command) -> std::io::Result<Running> {
        #[cfg(unix)]
        cmd.process_group(0);
        cmd.spawn().map(Running)
    }

    /// What it writes to standard output and error, when piped.
    pub fn output(&mut self) -> (Option<ChildStdout>, Option<ChildStderr>) {
        (self.0.stdout.take(), self.0.stderr.take())
    }

    pub async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.0.wait().await
    }

    /// Stops it and returns once git is gone.
    pub async fn stop(&mut self) {
        self.kill_group();
        let _ = self.0.kill().await;
    }

    fn kill_group(&self) {
        // The id is the group's too (`process_group(0)`), and ours for as
        // long as git was not waited for: after that there is none here.
        #[cfg(unix)]
        if let Some(id) = self.0.id().and_then(|id| libc::pid_t::try_from(id).ok())
            && id > 1
        {
            // SAFETY: a plain system call, for the group of our own child.
            unsafe { libc::kill(-id, libc::SIGKILL) };
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill_group();
    }
}

/// The most a git run may print (what a remote lists comes from the
/// remote). Of its messages the first part is kept.
const STDOUT_MAX: u64 = 64 << 20;
const STDERR_MAX: u64 = 64 << 10;

/// Runs `cmd` to the end within `limit`.
pub async fn run(mut cmd: Command, limit: Duration) -> Result<Run, GitError> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut git = Running::spawn(&mut cmd).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            GitError::Missing
        } else {
            GitError::Spawn(e.to_string())
        }
    })?;
    let (Some(out), Some(mut err)) = git.output() else {
        return Err(GitError::Spawn("no output pipes".into()));
    };
    let failed = |e: std::io::Error| GitError::Spawn(e.to_string());
    let printed = async {
        let mut text = Vec::new();
        let n = out
            .take(STDOUT_MAX + 1)
            .read_to_end(&mut text)
            .await
            .map_err(failed)?;
        if n as u64 > STDOUT_MAX {
            return Err(GitError::TooMuchOutput);
        }
        Ok(text)
    };
    let said = async {
        let mut text = Vec::new();
        (&mut err)
            .take(STDERR_MAX)
            .read_to_end(&mut text)
            .await
            .map_err(failed)?;
        tokio::io::copy(&mut err, &mut tokio::io::sink())
            .await
            .map_err(failed)?;
        Ok(text)
    };
    let done = async {
        let (stdout, stderr) = tokio::try_join!(printed, said)?;
        let status = git.wait().await.map_err(failed)?;
        Ok(Run {
            ok: status.success(),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    };
    // Leaving early drops `git`, which stops it.
    tokio::time::timeout(limit, done)
        .await
        .unwrap_or(Err(GitError::TimedOut))
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;

    /// A stand-in for a git that waits for a helper of its own: writes the
    /// helper's process id to `pid`.
    pub(crate) fn with_a_helper(pid: &Path) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "sleep 20 & echo $! >\"$0\"; wait"])
            .arg(pid)
            .kill_on_drop(true);
        c
    }

    /// Whether the helper started by [`with_a_helper`] ends soon.
    pub(crate) async fn helper_ends(pid: &Path) -> bool {
        let id: libc::pid_t = std::fs::read_to_string(pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(id > 1);
        for _ in 0..100 {
            // Signal 0 only asks whether the process is there.
            if unsafe { libc::kill(id, 0) } != 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_git_that_takes_too_long_is_stopped_with_its_helpers() {
        let t = tempfile::tempdir().unwrap();
        let pid = t.path().join("pid");
        let r = run(with_a_helper(&pid), Duration::from_secs(1)).await;
        assert!(matches!(r, Err(GitError::TimedOut)), "{r:?}");
        assert!(helper_ends(&pid).await, "the helper still runs");
    }

    #[tokio::test]
    async fn output_without_end_is_not_taken_in() {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "head -c 100000000 /dev/zero"]);
        let r = run(c, Duration::from_secs(60)).await;
        assert!(r.is_err(), "took {} bytes", r.unwrap().stdout.len());
        // Messages past what is kept do not block it.
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "head -c 1000000 /dev/zero >&2; echo done"]);
        let r = run(c, Duration::from_secs(60)).await.unwrap();
        assert!(r.ok && r.stdout == "done\n" && r.stderr.len() <= 64 << 10);
    }
}
