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

use std::process::{Command, ExitStatus};

/// Something other than Driver's own installer updates this executable, so
/// Driver's update check, `update --apply` and channel commands refuse and
/// point at it instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UpdateOwner {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Pacman,
    /// The app that carries this driver in its `Contents/Helpers`, by name
    /// (`Cua Spaces`). The driver updates with the app; the standalone
    /// installer would add a second driver beside it.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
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
    executable
        .parent()
        .filter(|bin| bin.ends_with("cua_driver/bin"))
        .and_then(std::path::Path::parent)
        .is_some_and(|package| package.join("__init__.py").is_file())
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
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    // A just-written executable is briefly ETXTBSY while a concurrent fork
    // still holds its write descriptor; that is not an answer, so retry.
    let mut attempts = 0;
    let mut child = loop {
        match Command::new(pacman)
            .args(["-Qoq", "--"])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => break child,
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 20 =>
            {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return false,
        }
    };
    let deadline = Instant::now() + timeout;
    cua_driver_core::process::wait_or_kill(&mut child, deadline, Duration::from_millis(10))
        .is_ok_and(|status| status.is_some_and(|status| status.success()))
}

/// The installer script the docs name.
const INSTALL_SCRIPT_URL: &str = if cfg!(windows) {
    "https://cua.ai/driver/install.ps1"
} else {
    "https://cua.ai/driver/install.sh"
};

/// Install one release: `version` pins it for the canonical installer script.
/// Returns the script's exit status.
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
    // On Windows, `Bypass` runs the script under the default execution policy,
    // and `-NoProfile` keeps the user's profile script out of the install.
    let (shell, args, script): (_, &[&str], _) = if cfg!(windows) {
        (
            "powershell.exe",
            &["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command"],
            format!("iwr -useb {INSTALL_SCRIPT_URL} | iex"),
        )
    } else {
        ("bash", &["-c"], manual_install_one_liner())
    };
    Command::new(shell)
        .env("CUA_DRIVER_RS_VERSION", version)
        .env("CUA_DRIVER_INSTALL_CHANNEL", "update_apply")
        .env("CUA_DRIVER_RELEASE_VERSION", version)
        .args(args)
        .arg(script)
        .status()
}

/// Whether a daemon answers on the default socket.
pub fn daemon_is_running() -> bool {
    crate::serve::is_daemon_listening(&crate::serve::default_socket_path())
}

/// The documented install command, for messages.
pub fn manual_install_one_liner() -> String {
    if cfg!(windows) {
        format!("irm {INSTALL_SCRIPT_URL} | iex")
    } else {
        format!("curl -fsSL {INSTALL_SCRIPT_URL} | bash")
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
    fn fake_pacman(root: &std::path::Path, script: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = root.join("pacman");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn ownership_requires_successful_query_with_literal_path() {
        let root = tempfile::tempdir().unwrap();
        let pacman = fake_pacman(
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
        let pacman = fake_pacman(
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
        let pacman = fake_pacman(root.path(), "exit 2");
        assert!(!pacman_owns_executable(
            &executable,
            &pacman,
            ANSWER_TIMEOUT
        ));
        fake_pacman(root.path(), "while :; do :; done");
        let started = std::time::Instant::now();
        assert!(!pacman_owns_executable(
            &executable,
            &pacman,
            PACMAN_QUERY_TIMEOUT
        ));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }
}
