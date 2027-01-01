// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Xwayland/Xorg `XAUTHORITY` auto-discovery for sessions where `DISPLAY` is
//! set without `XAUTHORITY` (see issue #1926).
//!
//! [`ensure_xauthority_discovered`] recovers the cookie from the running
//! same-user X server's `-auth` argument for the active `DISPLAY`, rejecting
//! symlinks, foreign or unreadable files, and cookies belonging to other
//! displays. It is a no-op when `XAUTHORITY` is already set, `DISPLAY` is
//! unset, or a private nested/injected Wayland session is active.

use crate::proc_fs::{effective_uid, read_proc_bytes_capped};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static DONE: OnceLock<()> = OnceLock::new();

/// Discover and export `XAUTHORITY` from the running same-user X server's
/// `-auth` argument when `DISPLAY` is set and `XAUTHORITY` is unset. Idempotent
/// (runs once per process) and safe to call eagerly at daemon startup.
pub fn ensure_xauthority_discovered() {
    DONE.get_or_init(|| {
        if let Some(auth) =
            discover_xauthority_in(Path::new("/proc"), effective_uid(), std::env::var_os)
        {
            std::env::set_var("XAUTHORITY", &auth);
            tracing::info!(
                target: "cua-driver",
                path = %auth.display(),
                "XAUTHORITY was unset; adopted the running X server's auth cookie (#1926)"
            );
        }
    });
}

fn is_valid_xauthority_file(path: &Path, uid: u32) -> bool {
    path.is_absolute()
        && path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.uid() == uid && m.mode() & 0o444 != 0)
        && fs::File::open(path).is_ok()
}

fn display_number(display: &OsStr) -> Option<u16> {
    let (host, local) = display.to_str()?.split_once(':')?;
    matches!(host, "" | "unix").then_some(())?;
    let (number, screen) = local.split_once('.').unwrap_or((local, "0"));
    screen.parse::<u16>().ok()?;
    number.parse().ok()
}

fn parse_xserver_cmdline(cmdline: &[u8]) -> (Option<&OsStr>, Option<&OsStr>) {
    let args = cmdline.split(|&b| b == 0).skip(1).map(OsStr::from_bytes);
    let display = args.clone().find(|arg| display_number(arg).is_some());
    let auth = args
        .skip_while(|arg| *arg != "-auth")
        .nth(1)
        .filter(|arg| !arg.is_empty());
    (display, auth)
}

fn discover_xauthority_in(
    proc_root: &Path,
    uid: u32,
    initial: impl Fn(&'static str) -> Option<OsString>,
) -> Option<PathBuf> {
    if initial("XAUTHORITY").is_some()
        || initial("CUA_WAYLAND_NEST").is_some()
        || initial("CUA_INJECT_SOCKET").is_some_and(|v| !v.is_empty())
    {
        return None;
    }
    let display = initial("DISPLAY").filter(|v| !v.is_empty())?;
    let target = display_number(&display);
    let self_pid = std::process::id();

    let mut servers = Vec::new();
    for entry in fs::read_dir(proc_root).ok()?.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let dir = entry.path();
        let Ok(comm) = fs::read_to_string(dir.join("comm")) else {
            continue;
        };
        if !matches!(comm.trim(), "Xwayland" | "Xorg" | "X") {
            continue;
        }
        if dir.metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid) {
            servers.push((pid, dir));
        }
    }
    servers.sort_unstable_by_key(|(pid, _)| *pid);

    let mut matched = Vec::new();
    let mut unknown_display = Vec::new();
    let mut excluded = BTreeSet::new();
    for (_, dir) in servers {
        let Ok(cmdline) = read_proc_bytes_capped(dir.join("cmdline")) else {
            continue;
        };
        let (server_display, auth) = parse_xserver_cmdline(&cmdline);
        let Some(auth_path) = auth.map(PathBuf::from) else {
            continue;
        };
        match server_display {
            Some(name) => {
                let number = display_number(name);
                if name == display.as_os_str() || (number.is_some() && number == target) {
                    matched.push(auth_path);
                } else if let Ok(canonical) = auth_path.canonicalize() {
                    excluded.insert(canonical);
                }
            }
            None => unknown_display.push(auth_path),
        }
    }

    if let Some(path) = matched
        .into_iter()
        .find(|path| is_valid_xauthority_file(path, uid))
    {
        return Some(path);
    }

    let mut candidates = BTreeMap::new();
    for path in unknown_display {
        if !is_valid_xauthority_file(&path, uid) {
            continue;
        }
        if let Ok(canonical) = path.canonicalize() {
            if !excluded.contains(&canonical) {
                candidates.entry(canonical).or_insert(path);
            }
        }
    }
    (candidates.len() == 1).then(|| candidates.into_values().next().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    struct FakeProc {
        root: tempfile::TempDir,
        proc: PathBuf,
    }

    impl FakeProc {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let proc = root.path().join("proc");
            fs::create_dir_all(&proc).unwrap();
            Self { root, proc }
        }

        fn auth(&self, name: &str) -> PathBuf {
            let path = self.root.path().join(name);
            fs::write(&path, b"cookie").unwrap();
            path
        }

        fn server(&self, pid: u32, comm: &str, args: &[&str]) {
            let dir = self.proc.join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
            let mut cmdline = Vec::new();
            for arg in args {
                cmdline.extend_from_slice(arg.as_bytes());
                cmdline.push(0);
            }
            fs::write(dir.join("cmdline"), cmdline).unwrap();
        }

        fn discover(&self, env: &[(&str, &str)]) -> Option<PathBuf> {
            discover_xauthority_in(&self.proc, effective_uid(), |key| {
                env.iter()
                    .find_map(|(k, v)| (*k == key).then(|| OsString::from(v)))
            })
        }
    }

    #[test]
    fn pairs_matching_xserver_and_ignores_other_displays() {
        let f = FakeProc::new();
        let auth0 = f.auth("auth0");
        let auth1 = f.auth("auth1");
        f.server(
            10,
            "Xwayland",
            &["Xwayland", ":0", "-auth", auth0.to_str().unwrap()],
        );
        f.server(
            20,
            "Xorg",
            &["Xorg", ":1.0", "-auth", auth1.to_str().unwrap()],
        );

        assert_eq!(f.discover(&[("DISPLAY", ":1")]), Some(auth1.clone()));
        assert_eq!(f.discover(&[("DISPLAY", "unix:1.0")]), Some(auth1));
        assert_eq!(f.discover(&[("DISPLAY", ":0.0")]), Some(auth0));
        assert_eq!(f.discover(&[("DISPLAY", ":2")]), None);
    }

    #[test]
    fn supports_unambiguous_displayfd_and_rejects_ambiguous_or_excluded() {
        let f = FakeProc::new();
        let auth0 = f.auth("auth0");
        let auth_fd1 = f.auth("auth_fd1");
        let auth_fd2 = f.auth("auth_fd2");
        f.server(
            10,
            "Xwayland",
            &["Xwayland", ":0", "-auth", auth0.to_str().unwrap()],
        );
        f.server(
            20,
            "Xorg",
            &[
                "Xorg",
                "-displayfd",
                "3",
                "-auth",
                auth_fd1.to_str().unwrap(),
            ],
        );
        assert_eq!(f.discover(&[("DISPLAY", ":1")]), Some(auth_fd1.clone()));

        // Competing -displayfd server with a different auth file is ambiguous -> None.
        f.server(
            30,
            "Xorg",
            &[
                "Xorg",
                "-displayfd",
                "4",
                "-auth",
                auth_fd2.to_str().unwrap(),
            ],
        );
        assert_eq!(f.discover(&[("DISPLAY", ":1")]), None);
    }

    #[test]
    fn rejects_symlink_unreadable_foreign_and_private_sessions() {
        let f = FakeProc::new();
        let real = f.auth("real");
        let link = f.root.path().join("link");
        symlink(&real, &link).unwrap();
        f.server(10, "Xorg", &["Xorg", ":0", "-auth", link.to_str().unwrap()]);
        assert_eq!(f.discover(&[("DISPLAY", ":0")]), None);

        let locked = f.auth("locked");
        if effective_uid() != 0 {
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            f.server(
                20,
                "Xorg",
                &["Xorg", ":1", "-auth", locked.to_str().unwrap()],
            );
            assert_eq!(f.discover(&[("DISPLAY", ":1")]), None);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
        }

        f.server(30, "Xorg", &["Xorg", ":2", "-auth", real.to_str().unwrap()]);
        assert_eq!(
            discover_xauthority_in(&f.proc, effective_uid().wrapping_add(1), |k| {
                (k == "DISPLAY").then(|| OsString::from(":2"))
            }),
            None
        );
        assert_eq!(
            f.discover(&[("DISPLAY", ":2"), ("CUA_WAYLAND_NEST", "")]),
            None
        );
        assert_eq!(
            f.discover(&[("DISPLAY", ":2"), ("CUA_INJECT_SOCKET", "/tmp/sock")]),
            None
        );
        assert_eq!(
            f.discover(&[("DISPLAY", ":2"), ("CUA_INJECT_SOCKET", "")]),
            Some(real.clone())
        );
        assert_eq!(
            f.discover(&[("DISPLAY", ":2"), ("XAUTHORITY", "/already/set")]),
            None
        );
        assert_eq!(f.discover(&[]), None);
    }
}
