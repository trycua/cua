// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver update --apply` implementation.
//!
//! Delegates the actual install work to the canonical installer scripts:
//! - Unix: `libs/cua-driver/scripts/install.sh` (delegates to
//!   `_install-rust.sh` by default)
//! - Windows: `libs/cua-driver/scripts/install.ps1`
//!
//! Why not reimplement the download / atomic-swap / GC in Rust? Those scripts
//! already solve the hard problems:
//! - target-triple → asset-name mapping (per-OS, per-arch)
//! - per-version dir layout (`packages/releases/<version>-<target>/`)
//! - atomic upgrade — symlink retarget on Unix, NTFS directory-junction
//!   retarget on Windows. A running daemon survives the swap because the
//!   kernel keeps the old inode alive (Unix) or the junction flip is a
//!   reparse-point swap that doesn't touch the locked .exe (Windows).
//! - GC of stale per-version dirs (`CUA_DRIVER_RS_KEEP_VERSIONS`)
//! - PATH wiring
//!
//! Treating "update" as a pinned re-install with `CUA_DRIVER_RS_VERSION` set
//! keeps install + update reading from one source of truth. Improvements to
//! the on-disk layout ship in the scripts and benefit both code paths.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Something other than Driver's own installer updates this executable, so
/// Driver's update check, `update --apply` and channel commands refuse and
/// point at it instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UpdateOwner {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Pacman,
    /// The app that embeds this driver or carries it in its
    /// `Contents/Helpers`, by name (`Cua Spaces`). The driver updates with the
    /// app; the standalone installer would add a second driver beside it.
    HostApp(String),
    /// The `cua-driver` Python package, which carries its own executable. The
    /// standalone installer writes somewhere else, so it would report success
    /// while the package's copy, usually first on PATH, stays old.
    PythonPackage,
}

impl UpdateOwner {
    pub(crate) fn guidance(&self) -> String {
        match self {
            Self::Pacman => {
                "This executable is managed by pacman. Update with `sudo pacman -Syu`; \
                 release selection and availability are controlled by your package repository. \
                 The upstream installer and stable/nightly channel switching are disabled."
                    .to_owned()
            }
            Self::HostApp(app) => format!(
                "This Cua Driver is part of {app} and updates with it. Update {app} itself \
                 (in Cua Spaces: Cua Spaces > Check for Updates…). The standalone installer and \
                 stable/nightly channel switching are disabled, so a second driver is never \
                 installed beside it."
            ),
            Self::PythonPackage => {
                "This Cua Driver was installed as a Python package. Update it in the same Python \
                 environment with `python -m pip install --upgrade cua-driver`. The standalone \
                 installer and stable/nightly channel switching are disabled, because they would \
                 add a second driver and leave this one unchanged."
                    .to_owned()
            }
        }
    }
}

/// Only positive ownership disables the upstream updater. Missing pacman,
/// failed queries, and unresolved paths retain unmanaged behavior.
pub(crate) fn update_owner() -> Option<UpdateOwner> {
    let host = std::env::var(cua_driver_core::HOST_BUNDLE_ID_ENV).ok();
    embedding_app(cua_driver_core::host_owned_runtime(), host).or_else(installed_by)
}

/// A host app owns the driver it embeds, wherever the executable is.
fn embedding_app(embedded: bool, bundle_id: Option<String>) -> Option<UpdateOwner> {
    let named = bundle_id.filter(|id| !id.trim().is_empty());
    embedded
        .then(|| UpdateOwner::HostApp(named.unwrap_or_else(|| "the app that embeds it".to_owned())))
}

fn installed_by() -> Option<UpdateOwner> {
    if in_python_package(&std::env::current_exe().ok()?) {
        return Some(UpdateOwner::PythonPackage);
    }
    #[cfg(target_os = "macos")]
    {
        let executable = std::fs::canonicalize(std::env::current_exe().ok()?).ok()?;
        host_app(&executable).map(UpdateOwner::HostApp)
    }
    #[cfg(target_os = "linux")]
    {
        let executable = std::env::current_exe().ok()?;
        pacman_owns_executable(
            &executable,
            std::path::Path::new("/usr/bin/pacman"),
            PACMAN_QUERY_TIMEOUT,
        )
        .then_some(UpdateOwner::Pacman)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// The `<App>` of `<App>.app/Contents/Helpers/<executable>`: the app that
/// ships this executable as a helper. Driver's own apps keep theirs in
/// `Contents/MacOS`.
#[cfg(any(target_os = "macos", test))]
fn host_app(path: &std::path::Path) -> Option<String> {
    let mut parents = path.ancestors().skip(1).map(|dir| dir.file_name());
    let helpers = parents.next().flatten()?;
    let contents = parents.next().flatten()?;
    let app = parents.next().flatten()?.to_str()?.strip_suffix(".app")?;
    (helpers == "Helpers" && contents == "Contents" && !app.is_empty()).then(|| app.to_owned())
}

/// Whether this is `cua_driver/bin/<executable>` of an importable package.
fn in_python_package(executable: &std::path::Path) -> bool {
    let Some(bin) = executable.parent() else {
        return false;
    };
    let Some(package) = bin.parent() else {
        return false;
    };
    bin.file_name().is_some_and(|name| name == "bin")
        && package.file_name().is_some_and(|name| name == "cua_driver")
        && package.join("__init__.py").is_file()
}

/// How long one ownership query may run before the install counts as unmanaged.
#[cfg(any(target_os = "linux", all(test, unix)))]
const PACMAN_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

#[cfg(any(target_os = "linux", all(test, unix)))]
fn pacman_owns_executable(
    executable: &std::path::Path,
    pacman: &std::path::Path,
    timeout: std::time::Duration,
) -> bool {
    if pacman_owns_path(executable, pacman, timeout) {
        return true;
    }
    executable.canonicalize().is_ok_and(|resolved| {
        resolved != executable && pacman_owns_path(&resolved, pacman, timeout)
    })
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn pacman_owns_path(
    path: &std::path::Path,
    pacman: &std::path::Path,
    timeout: std::time::Duration,
) -> bool {
    spawn(
        Command::new(pacman)
            .args(["-Qoq", "--"])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .ok()
    .and_then(|child| wait_bounded(child, timeout).ok().flatten())
    .is_some_and(|status| status.success())
}

/// Spawn, retrying while the executable is briefly ETXTBSY because a concurrent
/// fork still holds the write descriptor of a just-written file.
fn spawn(command: &mut Command) -> std::io::Result<Child> {
    let mut attempts = 0;
    loop {
        match command.spawn() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 20 =>
            {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// Wait for `child`, stopping it when `timeout` passes (`Ok(None)`).
fn wait_bounded(mut child: Child, timeout: Duration) -> std::io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(Some(status)) => return Ok(Some(status)),
            outcome => {
                let _ = child.kill();
                let _ = child.wait();
                return outcome;
            }
        }
    }
}

/// Canonical install-script URLs. Match what the docs print as the one-liner;
/// users who run `cua-driver update --apply` and re-run the printed manual
/// command land at the exact same script. Per-OS gating keeps the unused
/// constant from triggering `dead_code` on the platform that doesn't use it.
#[cfg(not(windows))]
const CANONICAL_INSTALL_SH: &str = "https://cua.ai/driver/install.sh";
#[cfg(windows)]
const CANONICAL_INSTALL_PS1: &str = "https://cua.ai/driver/install.ps1";

/// The env var both scripts honour to pin the target release tag. Set to a
/// bare version like `"0.2.18"` (no `cua-driver-rs-v` prefix). See
/// `libs/cua-driver/scripts/_install-rust.sh` + `install.ps1`.
const VERSION_PIN_ENV: &str = "CUA_DRIVER_RS_VERSION";
const INSTALL_CHANNEL_ENV: &str = "CUA_DRIVER_INSTALL_CHANNEL";
const RELEASE_VERSION_ENV: &str = "CUA_DRIVER_RELEASE_VERSION";
/// Tells the installer not to refresh the skill pack: `update --apply` does it
/// itself afterwards, bounded and with its own notice.
const NO_SKILLS_ENV: &str = "CUA_DRIVER_NO_SKILLS";

/// Invoke the canonical installer pinned to `version`. Returns the
/// installer's exit status so the caller can produce the right
/// "succeeded / failed — re-run manually" message.
pub fn run_install_script(version: &str) -> std::io::Result<ExitStatus> {
    run_install_script_with_owner(version, update_owner())
}

fn run_install_script_with_owner(
    version: &str,
    owner: Option<UpdateOwner>,
) -> std::io::Result<ExitStatus> {
    if let Some(owner) = owner {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            owner.guidance(),
        ));
    }
    install_command(version).status()
}

fn install_command(version: &str) -> Command {
    #[cfg(windows)]
    {
        // Match the documented Windows one-liner: `irm <url> | iex`.
        // -ExecutionPolicy Bypass lets the downloaded script run on
        // machines with the default restricted policy without requiring
        // the user to Set-ExecutionPolicy first. -NoProfile keeps any
        // user profile script from racing the install.
        let pwsh_cmd = format!("iwr -useb {CANONICAL_INSTALL_PS1} | iex");
        let mut command = Command::new("powershell.exe");
        command
            .env(VERSION_PIN_ENV, version)
            .env(INSTALL_CHANNEL_ENV, "update_apply")
            .env(RELEASE_VERSION_ENV, version)
            .env(NO_SKILLS_ENV, "1")
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &pwsh_cmd,
            ]);
        command
    }

    #[cfg(not(windows))]
    {
        // Match the canonical curl-piped-to-bash invocation. install.sh
        // delegates to the Rust implementation by default.
        // Without pipefail a failed download runs an empty script, and an
        // update that installed nothing would report success.
        let bash_cmd = format!("set -o pipefail; curl -fsSL {CANONICAL_INSTALL_SH} | bash");
        let mut command = Command::new("bash");
        command
            .env(VERSION_PIN_ENV, version)
            .env(INSTALL_CHANNEL_ENV, "update_apply")
            .env(RELEASE_VERSION_ENV, version)
            .env(NO_SKILLS_ENV, "1")
            .args(["-c", &bash_cmd]);
        command
    }
}

/// How long the skill-pack refresh after an update may take. The download
/// itself gives up after a minute.
const SKILL_REFRESH_TIMEOUT: Duration = Duration::from_secs(90);

/// Refresh the installed skill pack with the binary an update just installed,
/// whose version names the pack to fetch. Without a pack before the update
/// (`had_pack`) this does nothing: updating never installs skills unasked.
/// `Err` says why a refresh did not happen; the update itself has already
/// succeeded.
pub(crate) fn refresh_skill_pack(had_pack: bool) -> Result<(), String> {
    let binary = installed_binary().ok_or("could not locate the installed cua-driver")?;
    refresh_skill_pack_with(had_pack, &binary, SKILL_REFRESH_TIMEOUT)
}

fn refresh_skill_pack_with(had_pack: bool, binary: &Path, timeout: Duration) -> Result<(), String> {
    if !had_pack {
        return Ok(());
    }
    let launch = |error| format!("could not run {}: {error}", binary.display());
    let child = spawn(
        Command::new(binary)
            .args(["skills", "update"])
            .stdin(Stdio::null()),
    )
    .map_err(launch)?;
    match wait_bounded(child, timeout).map_err(launch)? {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(format!("`skills update` failed ({status})")),
        None => Err(format!(
            "`skills update` did not finish within {} seconds",
            timeout.as_secs()
        )),
    }
}

/// Where the installer puts the visible `cua-driver`. The running executable
/// is no guide: it can be the previous release's own folder.
fn installed_binary() -> Option<PathBuf> {
    let set = |name: &str| crate::env_vars::var_os(name).filter(|value| !value.is_empty());
    let dir = match set("CUA_DRIVER_RS_INSTALL_DIR") {
        Some(dir) => PathBuf::from(dir),
        None if cfg!(windows) => {
            PathBuf::from(set("LOCALAPPDATA")?).join(r"Programs\Cua\cua-driver\bin")
        }
        None => PathBuf::from(set("HOME")?).join(".local/bin"),
    };
    Some(dir.join(format!("cua-driver{}", std::env::consts::EXE_SUFFIX)))
}

/// True if the local cua-driver daemon is currently accepting connections
/// on its default socket / named pipe. Used post-install to decide whether
/// to print the "restart the daemon to pick up the new binary" hint.
pub fn daemon_is_running() -> bool {
    crate::serve::is_daemon_listening(&crate::serve::default_socket_path())
}

/// The platform-appropriate manual re-install command, used in both the
/// "available, run --apply" preview and the "apply failed, retry manually"
/// error message. Kept here so both messages stay in sync.
pub fn manual_install_one_liner() -> String {
    #[cfg(windows)]
    {
        format!("irm {CANONICAL_INSTALL_PS1} | iex")
    }
    #[cfg(not(windows))]
    {
        format!("curl -fsSL {CANONICAL_INSTALL_SH} | bash")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_install_never_starts_installer() {
        for (owner, guidance) in [
            (UpdateOwner::Pacman, "sudo pacman -Syu"),
            (
                UpdateOwner::HostApp("Other".to_owned()),
                "part of Other and updates with it",
            ),
            (
                UpdateOwner::PythonPackage,
                "python -m pip install --upgrade cua-driver",
            ),
        ] {
            let error = run_install_script_with_owner("0.24.0", Some(owner)).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains(guidance));
        }
    }

    #[test]
    fn only_a_helper_inside_an_app_is_owned_by_that_app() {
        use std::path::Path;
        for (path, app) in [
            (
                "/Applications/Cua Spaces.app/Contents/Helpers/cua-driver",
                Some("Cua Spaces"),
            ),
            (
                "/Users/me/Applications/Cua Spaces Local.app/Contents/Helpers/cua-driver",
                Some("Cua Spaces Local"),
            ),
            (
                "/Applications/Other.app/Contents/Helpers/cua-driver",
                Some("Other"),
            ),
            (
                "/Applications/CuaDriver.app/Contents/MacOS/cua-driver",
                None,
            ),
            ("/Users/me/.local/bin/cua-driver", None),
            ("/Applications/Helpers/Contents/Helpers/cua-driver", None),
            ("/opt/.app/Contents/Helpers/cua-driver", None),
            ("cua-driver", None),
        ] {
            assert_eq!(host_app(Path::new(path)).as_deref(), app, "{path}");
        }
    }

    /// Room for a fake pacman to answer on a loaded test host. The shipped
    /// bound is checked by the hung-query case below.
    #[cfg(unix)]
    const ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    #[cfg(unix)]
    fn fake_program(root: &std::path::Path, script: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = root.join("program");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn ownership_requires_successful_query_with_literal_path() {
        let root = tempfile::tempdir().unwrap();
        let pacman = fake_program(
            root.path(),
            "[ \"$1\" = -Qoq ] && [ \"$2\" = -- ] && [ \"$3\" = '/usr/bin/driver ; $(false)' ]",
        );
        assert!(pacman_owns_executable(
            std::path::Path::new("/usr/bin/driver ; $(false)"),
            &pacman,
            ANSWER_TIMEOUT
        ));
        assert!(!pacman_owns_executable(
            std::path::Path::new("/usr/bin/unmanaged"),
            &pacman,
            ANSWER_TIMEOUT
        ));
    }

    #[cfg(unix)]
    #[test]
    fn ownership_queries_symlink_target() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("packaged-driver");
        std::fs::write(&target, "fixture").unwrap();
        let link = root.path().join("driver");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let pacman = fake_program(
            root.path(),
            "case \"$3\" in */packaged-driver) exit 0;; *) exit 1;; esac",
        );
        assert!(pacman_owns_executable(&link, &pacman, ANSWER_TIMEOUT));
    }

    #[cfg(unix)]
    #[test]
    fn missing_failed_and_timed_out_queries_are_not_ownership() {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("missing-driver");
        assert!(!pacman_owns_executable(
            &executable,
            &root.path().join("missing-pacman"),
            ANSWER_TIMEOUT
        ));
        let pacman = fake_program(root.path(), "exit 2");
        assert!(!pacman_owns_executable(
            &executable,
            &pacman,
            ANSWER_TIMEOUT
        ));
        fake_program(root.path(), "while :; do :; done");
        let started = std::time::Instant::now();
        assert!(!pacman_owns_executable(
            &executable,
            &pacman,
            PACMAN_QUERY_TIMEOUT
        ));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn the_installer_leaves_the_skill_refresh_to_the_updater() {
        let command = install_command("0.89.0");
        let value = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| value)
                .map(|value| value.to_string_lossy().into_owned())
        };
        assert_eq!(value(NO_SKILLS_ENV).as_deref(), Some("1"));
        assert_eq!(value(VERSION_PIN_ENV).as_deref(), Some("0.89.0"));
    }

    #[test]
    fn the_refresh_runs_the_installers_visible_binary() {
        let mut env = crate::env_vars::Overrides::default();
        env.set("CUA_DRIVER_RS_INSTALL_DIR", "/opt/bin");
        let name = format!("cua-driver{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(installed_binary(), Some(Path::new("/opt/bin").join(&name)));
        env.set("CUA_DRIVER_RS_INSTALL_DIR", "");
        env.set("HOME", "/home/me");
        env.set("LOCALAPPDATA", "/home/me/local");
        let default = if cfg!(windows) {
            Path::new("/home/me/local").join(r"Programs\Cua\cua-driver\bin")
        } else {
            PathBuf::from("/home/me/.local/bin")
        };
        assert_eq!(installed_binary(), Some(default.join(name)));
    }

    #[cfg(unix)]
    #[test]
    fn the_refresh_runs_only_with_a_pack_and_reports_every_failure() {
        let root = tempfile::tempdir().unwrap();
        let log = root.path().join("args");
        // `fake_pacman` writes any script; here it plays the new cua-driver.
        let driver = fake_program(root.path(), &format!("echo \"$@\" > '{}'", log.display()));
        assert_eq!(
            refresh_skill_pack_with(false, &driver, ANSWER_TIMEOUT),
            Ok(())
        );
        assert!(!log.exists(), "no pack installed, so nothing may run");

        assert_eq!(
            refresh_skill_pack_with(true, &driver, ANSWER_TIMEOUT),
            Ok(())
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().trim(),
            "skills update"
        );

        fake_program(root.path(), "exit 3");
        let failed = refresh_skill_pack_with(true, &driver, ANSWER_TIMEOUT).unwrap_err();
        assert!(failed.contains("failed"), "{failed}");

        fake_program(root.path(), "while :; do :; done");
        let hung = refresh_skill_pack_with(true, &driver, Duration::from_millis(300)).unwrap_err();
        assert!(hung.contains("did not finish"), "{hung}");

        let missing = refresh_skill_pack_with(true, &root.path().join("none"), ANSWER_TIMEOUT);
        assert!(missing.unwrap_err().contains("could not run"));
    }
}
