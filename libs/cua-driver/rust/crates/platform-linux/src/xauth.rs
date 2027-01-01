// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Recover a missing desktop session or the authority for an explicit X11 display.

use crate::proc_fs::{effective_uid, read_proc_bytes_capped};
use crate::wayland_display::resolve_socket_path;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

type DisplayEnv = BTreeMap<&'static str, OsString>;

/// Run once at startup, before desktop classification and clipboard initialization.
pub fn ensure_xauthority_discovered() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        let missing = discover_display_env_in(
            std::env::var_os,
            effective_uid(),
            Path::new("/proc"),
            Path::new("/run/user"),
            Path::new("/tmp/.X11-unix"),
            std::env::var_os("HOME").as_deref().map(Path::new),
        );
        for (name, value) in missing {
            std::env::set_var(name, value);
        }
    });
}

fn entries(dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(dir).into_iter().flatten().flatten()
}

fn numbered_names(dir: &Path, prefix: &str) -> BTreeSet<(u32, OsString)> {
    entries(dir)
        .filter_map(|entry| {
            let name = entry.file_name();
            let n = name.to_str()?.strip_prefix(prefix)?;
            n.bytes().all(|b| b.is_ascii_digit()).then_some(())?;
            Some((n.parse().ok()?, name))
        })
        .collect()
}

fn is_unix_socket(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.file_type().is_socket())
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
    let local = text
        .strip_prefix(':')
        .or_else(|| text.strip_prefix("unix:"))?;
    let (number, screen) = local.split_once('.').unwrap_or((local, "0"));
    screen.parse::<u16>().ok()?;
    number.parse().ok()
}

fn fallback_authority(
    runtime: Option<&Path>,
    home: Option<&Path>,
    uid: u32,
    excluded: &BTreeSet<PathBuf>,
) -> Option<PathBuf> {
    let valid = |path: &PathBuf| !excluded.contains(path) && is_valid_xauthority_file(path, uid);
    runtime
        .into_iter()
        .flat_map(entries)
        .filter(|entry| {
            let name = entry.file_name();
            name.as_bytes().starts_with(b".mutter-Xwaylandauth.")
                || name.as_bytes().starts_with(b"xauth_")
        })
        .map(|entry| entry.path())
        .filter(valid)
        .filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path)))
        .max()
        .map(|(_, path)| path)
        .or_else(|| home.map(|dir| dir.join(".Xauthority")).filter(valid))
}

fn discover_display_env_in(
    initial: impl Fn(&'static str) -> Option<OsString>,
    uid: u32,
    proc_root: &Path,
    run_user_root: &Path,
    x11_socket_dir: &Path,
    home: Option<&Path>,
) -> DisplayEnv {
    let mut found = DisplayEnv::new();
    let enabled = |key| initial(key).is_some_and(|v| !v.is_empty());
    if enabled("CUA_WAYLAND_NEST") || enabled("CUA_INJECT_SOCKET") {
        return found;
    }
    let display = initial("DISPLAY");
    let need_auth = initial("XAUTHORITY").is_none();
    if display.is_some() && !need_auth {
        return found;
    }
    let runtime = initial("XDG_RUNTIME_DIR").map(PathBuf::from);
    let standard = run_user_root.join(uid.to_string());
    let base = runtime.as_deref().unwrap_or(&standard);
    let owned = |dir: &Path| {
        dir.is_absolute() && dir.metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid)
    };
    let wayland_socket = |name: &OsStr, dir: &Path| {
        let path = resolve_socket_path(false, Some(name), Some(dir.as_os_str())).ok()?;
        (owned(dir) && is_unix_socket(&path)).then_some(())?;
        path.canonicalize().ok()
    };
    if let Some(name) = initial("WAYLAND_DISPLAY").filter(|_| display.is_none()) {
        if runtime.is_none()
            && Path::new(&name).is_relative()
            && wayland_socket(&name, base).is_some()
        {
            found.insert("XDG_RUNTIME_DIR", base.into());
        }
        return found;
    }

    let target = display.as_deref().and_then(display_number);
    let live = |n| is_unix_socket(&x11_socket_dir.join(format!("X{n}")));
    let mut x11 = BTreeMap::new();
    if display.is_some() {
        x11.insert(target, None);
    }
    let mut excluded = BTreeSet::new();
    let mut wayland = BTreeMap::new();
    let mut x11_runtime = None;
    let self_pid = std::process::id();
    for (pid, name) in numbered_names(proc_root, "") {
        let dir = proc_root.join(name);
        if pid == self_pid || !owned(&dir) {
            continue;
        }
        let env = read_proc_bytes_capped(dir.join("environ")).unwrap_or_default();
        let get = |prefix: &[u8]| {
            env.split(|&b| b == 0)
                .find_map(|field| field.strip_prefix(prefix))
                .filter(|v| !v.is_empty())
                .map(OsStr::from_bytes)
        };
        let session = get(b"XDG_RUNTIME_DIR=").map(Path::new);
        if let Some(name) = get(b"WAYLAND_DISPLAY=").filter(|_| display.is_none()) {
            let dir = session.unwrap_or(base);
            if let Some(path) = wayland_socket(name, dir) {
                wayland
                    .entry(path)
                    .or_insert_with(|| (dir.to_owned(), name.to_owned()));
            }
        }

        let comm = fs::read_to_string(dir.join("comm")).unwrap_or_default();
        let server = matches!(comm.trim(), "Xwayland" | "Xorg" | "X");
        let cmdline;
        let (name, auth) = if server {
            cmdline = read_proc_bytes_capped(dir.join("cmdline")).unwrap_or_default();
            let args = cmdline.split(|&b| b == 0).map(OsStr::from_bytes);
            let name = args.clone().find(|s| display_number(s).is_some());
            (name, args.skip_while(|s| *s != "-auth").nth(1))
        } else {
            (get(b"DISPLAY="), get(b"XAUTHORITY="))
        };
        let Some(name) = name else { continue };
        let number = display_number(name);
        let matches = match display.as_deref() {
            Some(want) => name == want || number.is_some() && number == target,
            None => number.is_some_and(live),
        };
        if !matches {
            excluded.extend(auth.map(PathBuf::from));
            continue;
        }
        if x11_runtime.is_none() {
            x11_runtime = session.filter(|dir| owned(dir)).map(Path::to_owned);
        }
        let chosen = x11.entry(number).or_default();
        if let Some(path) = auth.map(Path::new) {
            if (server || chosen.is_none()) && is_valid_xauthority_file(path, uid) {
                *chosen = Some(path.to_owned());
            }
        }
    }
    if display.is_none() && wayland.is_empty() && owned(base) {
        for (_, name) in numbered_names(base, "wayland-") {
            if let Some(path) = wayland_socket(&name, base) {
                wayland
                    .entry(path)
                    .or_insert_with(|| (base.to_owned(), name));
            }
        }
    }
    if x11.len() > 1 || wayland.len() > 1 {
        tracing::warn!(
            x11_displays = x11.len(),
            wayland_sockets = wayland.len(),
            "ambiguous desktop sessions, leaving display environment unchanged"
        );
        return found;
    }
    let mut session = x11_runtime.as_deref();
    if let Some((path, (dir, name))) = wayland.first_key_value() {
        session = Some(dir);
        let absolute = runtime.as_ref().is_some_and(|r| r != dir);
        found.insert(
            "WAYLAND_DISPLAY",
            if absolute { path.into() } else { name.clone() },
        );
    }
    if let Some(dir) = session.filter(|_| display.is_none() && runtime.is_none()) {
        found.insert("XDG_RUNTIME_DIR", dir.into());
    }
    if let Some((number, auth)) = x11.into_iter().next() {
        if let Some(n) = number.filter(|_| display.is_none()) {
            found.insert("DISPLAY", format!(":{n}").into());
        }
        if need_auth {
            let auth = auth.or_else(|| {
                number.filter(|&n| live(n))?;
                let dir = runtime.as_deref().or(session).unwrap_or(base);
                fallback_authority(owned(dir).then_some(dir), home, uid, &excluded)
            });
            if let Some(path) = auth {
                found.insert("XAUTHORITY", path.into());
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, SystemTime};

    struct Session {
        _root: tempfile::TempDir,
        proc: PathBuf,
        runtime: PathBuf,
        x11: PathBuf,
        home: PathBuf,
    }

    impl Session {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let dir = |name: &str| {
                let path = root.path().join(name);
                fs::create_dir_all(&path).unwrap();
                path
            };
            Self {
                proc: dir("proc"),
                runtime: dir(&format!("run/user/{}", effective_uid())),
                x11: dir(".X11-unix"),
                home: dir("home"),
                _root: root,
            }
        }

        fn discover(&self, env: &[(&str, &str)]) -> DisplayEnv {
            let vars: BTreeMap<_, _> = env.iter().copied().collect();
            discover_display_env_in(
                |name| vars.get(name).map(OsString::from),
                effective_uid(),
                &self.proc,
                self.runtime.parent().unwrap(),
                &self.x11,
                Some(&self.home),
            )
        }

        fn process(&self, pid: u32, comm: &str, env: &str) -> PathBuf {
            let dir = self.proc.join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
            fs::write(dir.join("environ"), env).unwrap();
            dir
        }

        fn server(&self, pid: u32, comm: &str, display: &str, auth: &Path) {
            let dir = self.process(pid, comm, "");
            let args = format!("{comm}\0{display}\0-auth\0{}\0", auth.display());
            fs::write(dir.join("cmdline"), args).unwrap();
        }
    }

    fn file(path: PathBuf) -> PathBuf {
        fs::write(&path, "test").unwrap();
        path
    }

    #[test]
    fn a_rejected_display_cannot_supply_another_servers_authority() {
        let s = Session::new();
        file(s.x11.join("X0"));
        let _x = UnixListener::bind(s.x11.join("X1")).unwrap();
        let wrong = file(s.runtime.join(".mutter-Xwaylandauth.wrong"));
        let right = file(s.home.join("right"));
        s.server(10, "Xwayland", ":0", &wrong);
        s.server(11, "Xorg", "unix:1.0", &right);
        let found = s.discover(&[]);
        assert_eq!(found["DISPLAY"], ":1");
        assert_eq!(found["XAUTHORITY"], right.as_os_str());
        fs::remove_file(right).unwrap();
        assert!(!s.discover(&[]).contains_key("XAUTHORITY"));
    }

    #[test]
    fn explicit_x11_only_recovers_its_own_auth_even_with_a_host_compositor() {
        let s = Session::new();
        let _host = UnixListener::bind(s.runtime.join("wayland-0")).unwrap();
        let _x = UnixListener::bind(s.x11.join("X0")).unwrap();
        let _private = UnixListener::bind(s.x11.join("X99")).unwrap();
        let auth = file(s.home.join("private"));
        s.server(20, "Xwayland", ":0", &file(s.runtime.join("xauth_host")));
        s.server(21, "X", ":99", &auth);
        for display in [":99", ":99.0", "unix:99.1"] {
            assert_eq!(
                s.discover(&[("DISPLAY", display)]),
                DisplayEnv::from([("XAUTHORITY", auth.clone().into())])
            );
        }
        assert!(s
            .discover(&[("DISPLAY", ":99"), ("XAUTHORITY", "explicit")])
            .is_empty());
        assert!(s.discover(&[("DISPLAY", "localhost:99.0")]).is_empty());
    }

    #[test]
    fn auth_must_be_an_owned_readable_regular_file() {
        let s = Session::new();
        let uid = effective_uid();
        let auth = file(s.home.join("cookie"));
        let link = s.home.join(".Xauthority");
        symlink(&auth, &link).unwrap();
        assert!(is_valid_xauthority_file(&auth, uid));
        assert!(!is_valid_xauthority_file(&auth, uid.wrapping_add(1)));
        assert!(!is_valid_xauthority_file(&link, uid));
        assert!(!is_valid_xauthority_file(&s.home, uid));
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(!is_valid_xauthority_file(&auth, uid));
    }

    #[test]
    fn compositor_children_supply_the_session_and_paired_auth() {
        let s = Session::new();
        let _wl = UnixListener::bind(s.home.join("session")).unwrap();
        let _x = UnixListener::bind(s.x11.join("X3")).unwrap();
        let auth = file(s.home.join("cookie"));
        s.process(20, "sway", "");
        let runtime = s.home.display();
        s.process(
            21,
            "editor",
            &format!(
            "XDG_RUNTIME_DIR={runtime}\0WAYLAND_DISPLAY=session\0DISPLAY=unix:3.0\0XAUTHORITY={}\0",
            auth.display()
        ),
        );
        s.process(
            22,
            "terminal",
            &format!(
                "XDG_RUNTIME_DIR={runtime}\0WAYLAND_DISPLAY={runtime}/session\0DISPLAY=:3.1\0"
            ),
        );
        let found = s.discover(&[]);
        assert_eq!(found["XDG_RUNTIME_DIR"], s.home.as_os_str());
        assert_eq!(found["WAYLAND_DISPLAY"], "session");
        assert_eq!(found["DISPLAY"], ":3");
        assert_eq!(found["XAUTHORITY"], auth.as_os_str());
    }

    #[test]
    fn x11_processes_are_ordered_by_pid_and_a_server_cookie_takes_priority() {
        let s = Session::new();
        let _x = UnixListener::bind(s.x11.join("X2")).unwrap();
        let first = file(s.home.join("first"));
        let second = file(s.home.join("second"));
        let server = file(s.home.join("server"));
        for (pid, auth) in [(100_000_000, &second), (99_999_999, &first)] {
            let vars = format!(
                "DISPLAY=:2.0\0XDG_RUNTIME_DIR={}\0XAUTHORITY={}\0",
                s.home.display(),
                auth.display()
            );
            s.process(pid, "editor", &vars);
        }
        let found = s.discover(&[]);
        assert_eq!(found["XDG_RUNTIME_DIR"], s.home.as_os_str());
        assert_eq!(found["XAUTHORITY"], first.as_os_str());
        assert_eq!(
            s.discover(&[("DISPLAY", "unix:2")])["XAUTHORITY"],
            first.as_os_str()
        );
        s.server(100_000_001, "Xorg", ":2", &server);
        assert_eq!(s.discover(&[])["XAUTHORITY"], server.as_os_str());
    }

    #[test]
    fn explicit_wayland_only_fills_the_runtime_for_a_relative_socket() {
        let s = Session::new();
        let _x = UnixListener::bind(s.x11.join("X2")).unwrap();
        s.process(20, "editor", "DISPLAY=:2\0");
        let path = s.runtime.join("wayland-2");
        let _wl = UnixListener::bind(&path).unwrap();
        assert_eq!(
            s.discover(&[("WAYLAND_DISPLAY", "wayland-2")]),
            DisplayEnv::from([("XDG_RUNTIME_DIR", s.runtime.clone().into())])
        );
        assert!(s
            .discover(&[("WAYLAND_DISPLAY", path.to_str().unwrap())])
            .is_empty());
        assert!(s.discover(&[("WAYLAND_DISPLAY", "missing")]).is_empty());
    }

    #[test]
    fn ambiguity_in_either_protocol_blocks_all_adoption() {
        let s = Session::new();
        let _x0 = UnixListener::bind(s.x11.join("X0")).unwrap();
        let _x1 = UnixListener::bind(s.x11.join("X1")).unwrap();
        let _wl0 = UnixListener::bind(s.runtime.join("wayland-0")).unwrap();
        let _wl1 = UnixListener::bind(s.runtime.join("wayland-1")).unwrap();
        s.server(20, "Xwayland", ":0", &file(s.home.join("cookie")));
        assert!(s.discover(&[]).is_empty());
        s.process(21, "editor", "WAYLAND_DISPLAY=wayland-0\0");
        s.process(22, "terminal", "WAYLAND_DISPLAY=wayland-1\0");
        assert!(s.discover(&[]).is_empty());
        s.process(22, "terminal", "WAYLAND_DISPLAY=wayland-0\0DISPLAY=:1\0");
        assert!(s.discover(&[]).is_empty());
    }

    #[test]
    fn socket_fallback_ignores_files_and_respects_private_sessions() {
        let s = Session::new();
        file(s.runtime.join("wayland-0"));
        let _decoy = UnixListener::bind(s.runtime.join("wayland-1.lock")).unwrap();
        let _wl = UnixListener::bind(s.runtime.join("wayland-4")).unwrap();
        for key in ["CUA_WAYLAND_NEST", "CUA_INJECT_SOCKET"] {
            assert!(s.discover(&[(key, "1")]).is_empty());
            let found = s.discover(&[(key, "")]);
            assert_eq!(found["WAYLAND_DISPLAY"], "wayland-4");
            assert_eq!(found["XDG_RUNTIME_DIR"], s.runtime.as_os_str());
        }
    }

    #[test]
    fn aliases_of_one_socket_prefer_the_lowest_number() {
        let s = Session::new();
        let socket = s.runtime.join("session");
        let _wl = UnixListener::bind(&socket).unwrap();
        for n in [10, 2, 0] {
            let name = format!("wayland-{n}");
            symlink(&socket, s.runtime.join(&name)).unwrap();
            assert_eq!(s.discover(&[])["WAYLAND_DISPLAY"], name.as_str());
        }
    }

    #[test]
    fn fallback_requires_a_local_socket_and_orders_runtime_files_before_home() {
        let s = Session::new();
        let home = file(s.home.join(".Xauthority"));
        let display = [("DISPLAY", ":2.0")];
        assert!(s.discover(&display).is_empty());
        let _x = UnixListener::bind(s.x11.join("X2")).unwrap();
        assert_eq!(s.discover(&display)["XAUTHORITY"], home.as_os_str());
        let older = file(s.runtime.join("xauth_z"));
        let newer = file(s.runtime.join(".mutter-Xwaylandauth.a"));
        let epoch = SystemTime::UNIX_EPOCH;
        fs::File::open(&older).unwrap().set_modified(epoch).unwrap();
        fs::File::open(&newer)
            .unwrap()
            .set_modified(epoch + Duration::from_secs(1))
            .unwrap();
        assert_eq!(s.discover(&display)["XAUTHORITY"], newer.as_os_str());
        fs::File::open(&newer).unwrap().set_modified(epoch).unwrap();
        assert_eq!(s.discover(&display)["XAUTHORITY"], older.as_os_str());
    }

    #[test]
    fn ignores_self_foreign_processes_and_partial_display_values() {
        let s = Session::new();
        let _x = UnixListener::bind(s.x11.join("X1")).unwrap();
        s.process(std::process::id(), "self", "DISPLAY=:1\0");
        let partial = "\0DISPLAY=:1";
        let padding = "a".repeat(65_536 - partial.len());
        s.process(20, "editor", &format!("{padding}{partial}2\0"));
        assert!(s.discover(&[]).is_empty());
        s.process(21, "editor", "DISPLAY=:1\0");
        let foreign = discover_display_env_in(
            |_| None,
            effective_uid().wrapping_add(1),
            &s.proc,
            s.runtime.parent().unwrap(),
            &s.x11,
            None,
        );
        assert!(foreign.is_empty());
    }
}
