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
    let text = display.to_str()?;
    let (protocol, rest) = text
        .rsplit_once('/')
        .map_or((None, text), |(p, r)| (Some(p), r));
    let (host, local) = rest.rsplit_once(':')?;
    let is_local = matches!(
        (protocol, host),
        (None, "" | "unix") | (Some("unix" | "local"), _)
    );
    is_local.then_some(())?;
    let (number, screen) = local.split_once('.').unwrap_or((local, "0"));
    screen.parse::<u16>().ok()?;
    number.parse().ok()
}

struct ParsedServer<'a> {
    display: Option<u16>,
    raw_display: Option<&'a OsStr>,
    has_displayfd: bool,
    auth: Option<&'a OsStr>,
}

fn parse_xserver_cmdline(cmdline: &[u8]) -> ParsedServer<'_> {
    let mut args = cmdline.split(|&b| b == 0).skip(1).map(OsStr::from_bytes);
    let mut raw_display = None;
    let mut display = None;
    let mut has_displayfd = false;
    let mut auth = None;
    while let Some(arg) = args.next() {
        if arg == "-auth" {
            auth = args.next().filter(|v| !v.is_empty());
        } else if arg == "-displayfd" {
            has_displayfd = true;
            let _ = args.next();
        } else if display.is_none() {
            if let Some(n) = display_number(arg) {
                raw_display = Some(arg);
                display = Some(n);
            }
        }
    }
    if display.is_none() && !has_displayfd {
        display = Some(0);
    }
    ParsedServer {
        display,
        raw_display,
        has_displayfd,
        auth,
    }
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

    let mut saw_target_server = false;
    let mut dynamic_candidates = Vec::new();
    let mut excluded = BTreeSet::new();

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
        if !dir.metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid) {
            continue;
        }
        let Ok(cmdline) = read_proc_bytes_capped(dir.join("cmdline")) else {
            continue;
        };
        let parsed = parse_xserver_cmdline(&cmdline);
        let is_target = parsed.raw_display == Some(display.as_os_str())
            || (parsed.display.is_some() && parsed.display == target);
        if is_target {
            saw_target_server = true;
            if let Some(auth_path) = parsed.auth.map(PathBuf::from) {
                if is_valid_xauthority_file(&auth_path, uid) {
                    return Some(auth_path);
                }
            }
            continue;
        }
        let Some(auth_path) = parsed.auth.map(PathBuf::from) else {
            continue;
        };
        if parsed.has_displayfd && parsed.display.is_none() {
            dynamic_candidates.push((pid, auth_path));
        } else if is_valid_xauthority_file(&auth_path, uid) {
            if let Ok(canonical) = auth_path.canonicalize() {
                excluded.insert(canonical);
            }
        }
    }

    if saw_target_server {
        return None;
    }
    dynamic_candidates.sort_unstable_by_key(|(pid, _)| *pid);
    let mut candidates = BTreeMap::new();
    for (_, path) in dynamic_candidates {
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
    fn pairs_matching_xserver_including_unix_transport_and_ignores_other_displays() {
        let f = FakeProc::new();
        let auth0 = f.auth("auth0");
        let auth173 = f.auth("auth173");
        f.server(
            10,
            "Xwayland",
            &["Xwayland", ":0", "-auth", auth0.to_str().unwrap()],
        );
        f.server(
            20,
            "Xorg",
            &["Xorg", ":173", "-auth", auth173.to_str().unwrap()],
        );

        assert_eq!(f.discover(&[("DISPLAY", ":173")]), Some(auth173.clone()));
        assert_eq!(
            f.discover(&[("DISPLAY", "unix:173.0")]),
            Some(auth173.clone())
        );
        assert_eq!(
            f.discover(&[("DISPLAY", "unix/:173.0")]),
            Some(auth173.clone())
        );
        assert_eq!(
            f.discover(&[("DISPLAY", "unix/localhost:173.0")]),
            Some(auth173.clone())
        );
        assert_eq!(f.discover(&[("DISPLAY", "local/:173.0")]), Some(auth173));
        assert_eq!(f.discover(&[("DISPLAY", ":0.0")]), Some(auth0));
        assert_eq!(f.discover(&[("DISPLAY", ":2")]), None);
        assert_eq!(f.discover(&[("DISPLAY", "remote.host:173")]), None);
    }

    #[test]
    fn requires_displayfd_for_dynamic_fallback_and_suppresses_when_target_identified() {
        let f = FakeProc::new();
        let auth0 = f.auth("auth0");
        let auth_fd1 = f.auth("auth_fd1");
        let auth_fd2 = f.auth("auth_fd2");
        // Implicit :0 server (no positional display and no -displayfd) is treated as :0, not dynamic.
        f.server(10, "Xorg", &["Xorg", "-auth", auth0.to_str().unwrap()]);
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
        assert_eq!(f.discover(&[("DISPLAY", ":0")]), Some(auth0));
        assert_eq!(f.discover(&[("DISPLAY", ":1")]), Some(auth_fd1.clone()));

        // Identified target server with rejected symlink auth suppresses unrelated -displayfd fallback.
        let link = f.root.path().join("bad_link");
        symlink(&auth_fd1, &link).unwrap();
        f.server(25, "Xorg", &["Xorg", ":2", "-auth", link.to_str().unwrap()]);
        assert_eq!(f.discover(&[("DISPLAY", ":2")]), None);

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
            Some(real)
        );
        assert_eq!(
            f.discover(&[("DISPLAY", ":2"), ("XAUTHORITY", "/already/set")]),
            None
        );
        assert_eq!(f.discover(&[]), None);
    }
}
