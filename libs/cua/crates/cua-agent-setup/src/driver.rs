//! cua-driver, the background computer-use server agents launch as
//! `cua-driver mcp`: find the installed binary, check that it runs and
//! answers an MCP `initialize`, and install it with its own signed release
//! installer (`cua.ai/driver/install.sh`, which verifies each archive and,
//! on macOS, the CuaDriver.app signature) when it is missing.
//!
//! These are for a cua-driver installed on its own (`cua agents setup
//! --cua-driver`, the installers' `cua-driver` item): on macOS that is its
//! own app (`/Applications/CuaDriver.app`), which is what Accessibility and
//! Screen Recording are granted to.
//!
//! Cua Spaces for macOS (since 0.26.0) carries its own Cua Driver in
//! `Contents/Helpers/cua-driver`, run by the app's login item, so the
//! driver uses Cua Spaces' permissions. That app never locates, checks or
//! installs one here: it passes its bundled binary and arguments to
//! Connect as a [`crate::connection::DriverTarget`], and Connect writes
//! exactly that entry ([`crate::AgentSetup::connect_driver`]).

use crate::{HostEnv, Os, is_executable};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

/// cua-driver's release installer for macOS and Linux.
pub const INSTALL_URL: &str = "https://cua.ai/driver/install.sh";

/// cua-driver's release installer for Windows.
pub const INSTALL_URL_WINDOWS: &str = "https://cua.ai/driver/install.ps1";

/// How long `cua-driver mcp` may take to answer `initialize`.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the release installer may run.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// How long downloading the release installer (a small script) may take.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// The command a person runs to install cua-driver themselves.
pub fn install_command(os: Os) -> String {
    if os == Os::Windows {
        format!("& ([scriptblock]::Create((irm {INSTALL_URL_WINDOWS})))")
    } else {
        format!("/bin/bash -c \"$(curl -fsSL {INSTALL_URL})\"")
    }
}

fn exe_name(os: Os) -> &'static str {
    if os == Os::Windows {
        "cua-driver.exe"
    } else {
        "cua-driver"
    }
}

/// Where an installed cua-driver is, in order: on `env`'s PATH (which
/// includes `~/.local/bin`, where the installer links it), `~/.local/bin`,
/// then inside `CuaDriver.app` in the app folders (macOS).
pub fn locate(env: &HostEnv) -> Option<PathBuf> {
    let exe = exe_name(env.os);
    let mut candidates: Vec<PathBuf> = env.which("cua-driver").into_iter().collect();
    candidates.push(env.home.join(".local").join("bin").join(exe));
    if env.os == Os::Windows
        && let Some(local) = env.var("LOCALAPPDATA")
    {
        candidates.push(
            Path::new(local)
                .join("Programs")
                .join("Cua")
                .join("cua-driver")
                .join("bin")
                .join(exe),
        );
    }
    if env.os == Os::MacOs {
        for d in &env.app_dirs {
            candidates.push(crate::join_rel(d, "CuaDriver.app/Contents/MacOS").join(exe));
        }
    }
    candidates.into_iter().find(|p| is_executable(p))
}

/// The absolute path `command` launches: itself when absolute, else the
/// match on `env`'s PATH. GUI agents (VS Code, Claude Desktop) start
/// servers without the user's shell PATH, so a bare name is not enough.
pub fn resolve(env: &HostEnv, command: &str) -> Option<PathBuf> {
    let p = Path::new(command);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else if command == "cua-driver" || command == "cua-driver.exe" {
        locate(env)
    } else {
        env.which(command)
    }
}

/// Checks that `command` runs and that `command mcp` answers an MCP
/// `initialize`. Ok carries the server's reported version (may be empty);
/// Err is a plain reason.
pub fn check(command: &Path) -> Result<String, String> {
    if !command.exists() {
        return Err(format!(
            "cua-driver isn't installed ({} doesn't exist)",
            command.display()
        ));
    }
    if !is_executable(command) {
        return Err(format!(
            "cua-driver at {} isn't an executable file",
            command.display()
        ));
    }
    let mut cmd = Command::new(command);
    no_window(&mut cmd);
    let mut child = cmd
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cua-driver at {} doesn't run: {e}", command.display()))?;
    let init = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "cua-agent-setup", "version": env!("CARGO_PKG_VERSION")},
        },
    });
    let mut stdin = child.stdin.take();
    let wrote = stdin
        .as_mut()
        .map(|s| writeln!(s, "{init}").and_then(|_| s.flush()))
        .unwrap_or(Ok(()));
    let (tx, rx) = mpsc::channel();
    if let Some(out) = child.stdout.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                    continue;
                };
                if v.get("id") == Some(&serde_json::json!(1)) {
                    let _ = tx.send(v);
                    break;
                }
            }
        });
    }
    let answer = rx.recv_timeout(CHECK_TIMEOUT);
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let answer = match answer {
        Ok(v) => v,
        Err(_) => {
            let early = wrote
                .err()
                .map(|e| format!(" (it exited early: {e})"))
                .unwrap_or_default();
            return Err(format!(
                "`{} mcp` didn't answer an MCP initialize{early}",
                command.display()
            ));
        }
    };
    if let Some(e) = answer.get("error") {
        let msg = e.get("message").and_then(|m| m.as_str()).unwrap_or("error");
        return Err(format!(
            "`{} mcp` refused an MCP initialize: {msg}",
            command.display()
        ));
    }
    let result = answer.get("result").ok_or_else(|| {
        format!(
            "`{} mcp` sent an MCP answer without a result",
            command.display()
        )
    })?;
    Ok(result
        .pointer("/serverInfo/version")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string())
}

/// Windows' own PowerShell, by its full path: a bare name also finds one next
/// to this program or in any folder on PATH.
fn powershell(system_root: Option<std::ffi::OsString>) -> PathBuf {
    let root = system_root
        .and_then(|r| r.into_string().ok())
        // `C:\...`, spelled out so it holds wherever this is built.
        .filter(|r| r.get(1..3) == Some(":\\"))
        .unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(format!(
        r"{}\System32\WindowsPowerShell\v1.0\powershell.exe",
        root.trim_end_matches('\\')
    ))
}

/// Runs cua-driver's release installer (the same one `cua.ai/install.sh
/// --only cua-driver` runs) for `env`'s home. Err is a plain reason.
pub fn install(env: &HostEnv) -> Result<(), String> {
    let log_dir = env.cua_home().join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("cua-driver-install.log");
    let log = std::fs::File::create(&log_path)
        .map_err(|e| format!("can't write {}: {e}", log_path.display()))?;
    let log2 = log
        .try_clone()
        .map_err(|e| format!("can't write {}: {e}", log_path.display()))?;
    let mut script = None;
    let mut cmd = if env.os == Os::Windows {
        let mut c = Command::new(powershell(std::env::var_os("SystemRoot")));
        no_window(&mut c);
        c.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &install_command(Os::Windows),
        ]);
        c
    } else {
        // Download first, then run: a failed download never runs a partial
        // script (the shape cua.ai/install.sh uses).
        let file = download_installer(env, &log_dir, DOWNLOAD_TIMEOUT)?;
        let mut c = Command::new("/bin/bash");
        c.arg(&file);
        script = Some(file);
        c
    };
    no_window(&mut cmd);
    cmd.env("HOME", &env.home)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log2));
    let result = run_bounded(cmd, INSTALL_TIMEOUT);
    if let Some(f) = script {
        let _ = std::fs::remove_file(f);
    }
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "the cua-driver installer failed{} (log: {})",
            last_error_line(&log_path)
                .map(|l| format!(": {l}"))
                .unwrap_or_default(),
            log_path.display()
        )),
        Err(e) => Err(format!("{e} (log: {})", log_path.display())),
    }
}

/// Downloads the release installer into a new owner-only file in `dir` (cua's
/// own folder, not the shared temporary one: bash runs what is in it) within
/// `limit`, and returns the file.
fn download_installer(env: &HostEnv, dir: &Path, limit: Duration) -> Result<PathBuf, String> {
    let curl = env
        .which("curl")
        .ok_or("curl, which downloads the cua-driver installer, isn't installed")?;
    let (out, file) = crate::fsutil::create_private(
        &dir.join(format!("cua-driver-install-{}.sh", std::process::id())),
    )
    .map_err(|e| format!("can't write the cua-driver installer: {e}"))?;
    let mut dl = crate::connection::base_command(env, &curl);
    dl.args(["-fsSL", "--retry", "2", "--connect-timeout", "20"])
        .arg(INSTALL_URL)
        .stdout(Stdio::from(out))
        .stderr(Stdio::piped());
    let why = match crate::connection::run_bounded(&mut dl, limit) {
        Ok((status, _, _)) if status.success() => return Ok(file),
        Ok((_, _, stderr)) => String::from_utf8_lossy(&stderr).trim().to_string(),
        Err(e) => format!("curl: {e}"),
    };
    let _ = std::fs::remove_file(&file);
    Err(format!(
        "couldn't download the cua-driver installer from {INSTALL_URL}: {why}"
    ))
}

/// A usable cua-driver: the installed one when it passes [`check`], else
/// (when `install`) a fresh install from the release, checked again. Err is
/// a plain reason.
pub fn ensure(env: &HostEnv, install: bool) -> Result<PathBuf, String> {
    let first = match locate(env) {
        Some(p) => match check(&p) {
            Ok(_) => return Ok(p),
            Err(e) => e,
        },
        None => "cua-driver isn't installed".to_string(),
    };
    if !install {
        return Err(first);
    }
    self::install(env)?;
    let p = locate(env).ok_or_else(|| {
        "the cua-driver installer finished, but no cua-driver was found".to_string()
    })?;
    check(&p)?;
    Ok(p)
}

fn run_bounded(mut cmd: Command, limit: Duration) -> Result<bool, String> {
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("couldn't start the cua-driver installer: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "the cua-driver installer didn't finish within {} minutes",
                    limit.as_secs() / 60
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(250)),
            Err(e) => return Err(format!("the cua-driver installer: {e}")),
        }
    }
}

/// The installer's last `error:` line, else its last line.
fn last_error_line(log: &Path) -> Option<String> {
    let text = std::fs::read_to_string(log).ok()?;
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines
        .iter()
        .rev()
        .find(|l| l.to_ascii_lowercase().starts_with("error"))
        .or(lines.last())
        .map(|l| l.chars().take(200).collect())
}

fn no_window(_cmd: &mut Command) {
    // The app runs this from a GUI process: no console window.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        _cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

#[cfg(test)]
mod powershell_tests {
    use super::*;

    #[test]
    fn powershell_is_windows_own_by_its_full_path() {
        let at = |root: Option<&str>| powershell(root.map(Into::into)).display().to_string();
        let own = |root: &str| format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe");
        assert_eq!(at(Some(r"D:\Win\")), own(r"D:\Win"));
        for bad in [None, Some(""), Some("."), Some(r"Windows")] {
            assert_eq!(at(bad), own(r"C:\Windows"));
        }
    }
}

#[cfg(all(test, unix))]
mod download_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// An env whose `curl` is `body`.
    fn env(d: &Path, body: &str) -> HostEnv {
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let tmp = bin.join("curl.new");
        std::fs::write(&tmp, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&tmp, bin.join("curl")).unwrap();
        let mut env = HostEnv::isolated(d);
        env.path = vec![bin, "/usr/bin".into(), "/bin".into()];
        env
    }

    #[test]
    fn the_installer_lands_in_a_new_private_file() {
        let d = tempfile::tempdir().unwrap();
        let env = env(d.path(), "echo 'echo hi'");
        // A link waiting at the name is not written through.
        let theirs = d.path().join("theirs");
        std::fs::write(&theirs, "mine").unwrap();
        let name = format!("cua-driver-install-{}.sh", std::process::id());
        std::os::unix::fs::symlink(&theirs, d.path().join(name)).unwrap();
        let file = download_installer(&env, d.path(), Duration::from_secs(20)).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "echo hi\n");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "mine");
    }

    #[test]
    fn a_download_that_fails_or_never_ends_leaves_nothing() {
        let d = tempfile::tempdir().unwrap();
        for (body, limit, says) in [
            ("echo 'curl: (6) no host' >&2; exit 6", 20_000, "no host"),
            ("exec sleep 30", 300, "didn't finish"),
        ] {
            let env = env(d.path(), body);
            let dir = d.path().join("logs");
            std::fs::create_dir_all(&dir).unwrap();
            let e = download_installer(&env, &dir, Duration::from_millis(limit)).unwrap_err();
            assert!(e.contains(says), "{e}");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        }
    }
}
