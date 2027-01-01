// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Recover a missing desktop session or the authority for an explicit X11 display.

use crate::proc_fs::{effective_uid, read_proc_bytes_capped};
use crate::wayland_display::resolve_socket_path;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

type Env = BTreeMap<&'static str, OsString>;

static DONE: OnceLock<()> = OnceLock::new();

/// Run once at startup, before desktop classification and clipboard initialization.
pub fn ensure_xauthority_discovered() {
    DONE.get_or_init(|| {
        for (name, value) in discover(Path::new("/"), effective_uid(), std::env::var_os) {
            std::env::set_var(name, value);
        }
    });
}

fn listening(path: &Path) -> bool {
    crate::wayland::connect_unix(path, std::time::Duration::from_millis(20)).is_ok()
}

fn numbered_names(dir: &Path, prefix: &str) -> BTreeSet<(u32, OsString)> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter_map(|entry| {
            let name = entry.file_name();
            let n = name.to_str()?.strip_prefix(prefix)?;
            n.bytes().all(|b| b.is_ascii_digit()).then_some(())?;
            Some((n.parse().ok()?, name))
        })
        .collect()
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

fn discover(root: &Path, uid: u32, initial: impl Fn(&'static str) -> Option<OsString>) -> Env {
    let mut found = Env::new();
    let display = initial("DISPLAY");
    let need_auth = initial("XAUTHORITY").is_none();
    if initial("CUA_WAYLAND_NEST").is_some()
        || initial("CUA_INJECT_SOCKET").is_some_and(|v| !v.is_empty())
        || display.is_some() && !need_auth
    {
        return found;
    }
    let owned =
        |p: &Path| p.is_absolute() && p.metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid);
    let runtime = initial("XDG_RUNTIME_DIR").map(PathBuf::from);
    let standard = root.join(format!("run/user/{uid}"));
    let base = runtime.as_deref().unwrap_or(&standard);
    let mut wayland = BTreeMap::new();
    let mut add_wl = |dir: &Path, name: &OsStr| {
        let socket = resolve_socket_path(false, Some(name), Some(dir.as_os_str())).ok()?;
        let path = socket.canonicalize().ok()?;
        (owned(dir) && (wayland.contains_key(&path) || listening(&socket))).then_some(())?;
        let dir = dir.canonicalize().ok()?;
        wayland.entry(path).or_insert((dir, name.to_owned()));
        Some(())
    };
    if let Some(name) = initial("WAYLAND_DISPLAY").filter(|_| display.is_none()) {
        if runtime.is_none() && Path::new(&name).is_relative() && add_wl(base, &name).is_some() {
            found.insert("XDG_RUNTIME_DIR", base.into());
        }
        return found;
    }

    let target = display.as_deref().and_then(display_number);
    let live = |n| listening(&root.join(format!("tmp/.X11-unix/X{n}")));
    let mut x11 = BTreeSet::new();
    let mut pair = |name: Option<&OsStr>,
                    auth: Option<&OsStr>,
                    paths: &mut Vec<_>,
                    excluded: &mut BTreeSet<_>| {
        let n = name.and_then(display_number);
        let matched = match display.as_deref() {
            Some(want) => name == Some(want) || n.is_some() && n == target,
            None => n.is_some_and(|n| x11.contains(&n) || live(n) && x11.insert(n)),
        };
        if matched {
            paths.extend(auth.map(PathBuf::from));
        } else {
            excluded.extend(auth.and_then(|p| Path::new(p).canonicalize().ok()));
        }
        matched
    };
    let valid = |path: &Path, excluded: &BTreeSet<PathBuf>| {
        let canonical = path.canonicalize().ok()?;
        (!excluded.contains(&canonical) && is_valid_xauthority_file(path, uid)).then_some(canonical)
    };
    let (mut servers, mut clients) = (Vec::new(), Vec::new());
    let mut excluded = BTreeSet::new();
    let mut processes = Vec::new();
    let proc_root = root.join("proc");
    for (pid, name) in numbered_names(&proc_root, "") {
        let dir = proc_root.join(name);
        if pid == std::process::id() || !owned(&dir) {
            continue;
        }
        let comm = fs::read_to_string(dir.join("comm")).unwrap_or_default();
        let mut matched = false;
        if matches!(comm.trim(), "Xwayland" | "Xorg" | "X") {
            let cmd = read_proc_bytes_capped(dir.join("cmdline")).unwrap_or_default();
            let args = cmd.split(|&b| b == 0).map(OsStr::from_bytes);
            let name = args.clone().find(|s| display_number(s).is_some());
            let auth = args.skip_while(|s| *s != "-auth").nth(1);
            matched = pair(name, auth, &mut servers, &mut excluded);
        }
        processes.push((dir, matched));
    }
    if display.is_some() {
        if let Some(auth) = servers.iter().find_map(|p| valid(p, &excluded)) {
            return Env::from([("XAUTHORITY", auth.into())]);
        }
    }

    let mut runtimes = BTreeSet::from([base.to_owned()]);
    let mut x11_dirs = Vec::new();
    let mut linked = false;
    for (dir, server) in processes {
        let env = read_proc_bytes_capped(dir.join("environ")).unwrap_or_default();
        let get = |key: &[u8]| {
            env.split(|&b| b == 0)
                .find_map(|f| f.strip_prefix(key))
                .filter(|v| !v.is_empty())
                .map(OsStr::from_bytes)
        };
        let name = get(b"DISPLAY=");
        let auth = name.and_then(|_| get(b"XAUTHORITY="));
        let client = pair(name, auth, &mut clients, &mut excluded);
        if display.is_none() {
            let session = get(b"XDG_RUNTIME_DIR=").map(Path::new);
            if let Some(name) = get(b"WAYLAND_DISPLAY=") {
                linked |= add_wl(session.unwrap_or(base), name).is_some() && client;
            }
            if let Some(path) = session.filter(|p| owned(p)) {
                runtimes.insert(path.to_owned());
                if server || client {
                    x11_dirs.extend(path.canonicalize());
                }
            }
        }
    }
    for dir in runtimes.iter().filter(|p| display.is_none() && owned(p)) {
        for (_, name) in numbered_names(dir, "wayland-") {
            add_wl(dir, &name);
        }
    }
    let eligible = |p: &PathBuf| valid(p, &excluded);
    let mut servers = servers.iter().filter_map(eligible);
    let mixed = wayland.values().any(|(dir, _)| {
        !x11.is_empty()
            && !linked
            && !x11_dirs.contains(dir)
            && !servers.clone().any(|p| p.starts_with(dir))
    });
    if x11.len() > 1 || wayland.len() > 1 || mixed {
        tracing::warn!("ambiguous desktop sessions, leaving display environment unchanged");
        return found;
    }
    let mut session = x11_dirs.first();
    if let Some((path, (dir, name))) = wayland.first_key_value() {
        session = Some(dir);
        let absolute = runtime.as_ref().is_some_and(|r| r != dir);
        let socket = if absolute { path.into() } else { name.clone() };
        found.insert("WAYLAND_DISPLAY", socket);
    }
    if let Some(dir) = session.filter(|_| runtime.is_none()) {
        found.insert("XDG_RUNTIME_DIR", dir.into());
    }
    found.extend(x11.first().map(|n| ("DISPLAY", format!(":{n}").into())));
    let mut auth = servers.next().or_else(|| clients.iter().find_map(eligible));
    if need_auth && auth.is_none() && (!x11.is_empty() || target.is_some_and(live)) {
        auth = initial("HOME").and_then(|h| eligible(&Path::new(&h).join(".Xauthority")));
    }
    if let Some(path) = auth.filter(|_| need_auth) {
        found.insert("XAUTHORITY", path.into());
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::os::unix::net::UnixListener;
    use std::time::SystemTime;

    struct Session {
        root: tempfile::TempDir,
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
                x11: dir("tmp/.X11-unix"),
                home: dir("home"),
                root,
            }
        }

        fn discover(&self, env: &[(&str, &str)]) -> Env {
            let mut vars: BTreeMap<_, _> = env.iter().copied().collect();
            vars.insert("HOME", self.home.to_str().unwrap());
            discover(self.root.path(), effective_uid(), |name| {
                vars.get(name).map(OsString::from)
            })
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
                Env::from([("XAUTHORITY", auth.clone().into())])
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
                "XDG_RUNTIME_DIR={runtime}\0WAYLAND_DISPLAY=session\0\
                 DISPLAY=unix:3.0\0XAUTHORITY={}\0",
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
            Env::from([("XDG_RUNTIME_DIR", s.runtime.clone().into())])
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
    fn an_exported_wayland_socket_does_not_hide_other_listeners() {
        let s = Session::new();
        let _wl = UnixListener::bind(s.runtime.join("wayland-0")).unwrap();
        s.process(20, "editor", "WAYLAND_DISPLAY=wayland-0\0");
        for dir in [&s.runtime, &s.home] {
            s.process(21, "shell", &format!("XDG_RUNTIME_DIR={}\0", dir.display()));
            let other = UnixListener::bind(dir.join("wayland-1")).unwrap();
            assert!(s.discover(&[]).is_empty());
            drop(other);
            assert_eq!(s.discover(&[])["WAYLAND_DISPLAY"], "wayland-0");
        }
    }

    #[test]
    fn mixed_displays_require_a_shared_process_or_runtime() {
        let s = Session::new();
        let _x = UnixListener::bind(s.x11.join("X45")).unwrap();
        let _wl = UnixListener::bind(s.runtime.join("wayland-0")).unwrap();
        s.process(20, "compositor", "WAYLAND_DISPLAY=wayland-0\0");
        s.process(21, "client", "DISPLAY=:45\0");
        assert!(s.discover(&[]).is_empty());
        let x_env = format!("DISPLAY=:45\0XDG_RUNTIME_DIR={}\0", s.home.display());
        s.process(21, "client", &x_env);
        assert!(s.discover(&[]).is_empty());

        let alias = s.home.join("runtime");
        symlink(&s.runtime, &alias).unwrap();
        for evidence in [
            "WAYLAND_DISPLAY=wayland-0".to_owned(),
            format!("XDG_RUNTIME_DIR={}", alias.display()),
        ] {
            s.process(22, "terminal", &format!("DISPLAY=unix:45.1\0{evidence}\0"));
            let found = s.discover(&[]);
            assert_eq!(found["DISPLAY"], ":45");
            assert_eq!(found["WAYLAND_DISPLAY"], "wayland-0");
            assert_eq!(found["XDG_RUNTIME_DIR"], s.runtime.as_os_str());
        }
    }

    #[test]
    fn only_a_valid_server_authority_inside_the_wayland_runtime_links_sessions() {
        let s = Session::new();
        let _x = UnixListener::bind(s.x11.join("X45")).unwrap();
        let _wl = UnixListener::bind(s.runtime.join("wayland-0")).unwrap();
        let cookie = s.runtime.join(".mutter-Xwaylandauth.active");
        s.server(20, "Xwayland", ":45", &cookie);
        assert!(s.discover(&[]).is_empty());
        file(cookie.clone());
        let found = s.discover(&[]);
        assert_eq!(found["DISPLAY"], ":45");
        assert_eq!(found["XAUTHORITY"], cookie.as_os_str());
        assert_eq!(found["WAYLAND_DISPLAY"], "wayland-0");

        s.process(
            21,
            "client",
            &format!("DISPLAY=:46\0XAUTHORITY={}\0", cookie.display()),
        );
        assert!(s.discover(&[]).is_empty());
        fs::write(
            s.proc.join("20/environ"),
            format!("XDG_RUNTIME_DIR={}\0", s.runtime.display()),
        )
        .unwrap();
        let found = s.discover(&[]);
        assert_eq!(found["DISPLAY"], ":45");
        assert_eq!(found["WAYLAND_DISPLAY"], "wayland-0");
        assert!(!found.contains_key("XAUTHORITY"));
    }

    #[test]
    fn socket_fallback_ignores_files_and_respects_private_sessions() {
        let s = Session::new();
        file(s.runtime.join("wayland-0"));
        let _decoy = UnixListener::bind(s.runtime.join("wayland-1.lock")).unwrap();
        let _wl = UnixListener::bind(s.runtime.join("wayland-4")).unwrap();
        for key in ["CUA_WAYLAND_NEST", "CUA_INJECT_SOCKET"] {
            assert!(s.discover(&[(key, "1")]).is_empty());
        }
        assert!(s.discover(&[("CUA_WAYLAND_NEST", "")]).is_empty());
        let found = s.discover(&[("CUA_INJECT_SOCKET", "")]);
        assert_eq!(found["WAYLAND_DISPLAY"], "wayland-4");
        assert_eq!(found["XDG_RUNTIME_DIR"], s.runtime.as_os_str());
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
        s.process(20, "client", "WAYLAND_DISPLAY=session\0");
        assert_eq!(s.discover(&[])["WAYLAND_DISPLAY"], "session");
    }

    #[test]
    fn fallback_requires_a_live_local_socket_and_ignores_orphaned_runtime_files() {
        let s = Session::new();
        let home = file(s.home.join(".Xauthority"));
        fs::File::open(&home)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        file(s.runtime.join("xauth_z"));
        file(s.runtime.join(".mutter-Xwaylandauth.newer"));
        let display = [("DISPLAY", ":2.0")];
        assert!(s.discover(&display).is_empty());
        let x = UnixListener::bind(s.x11.join("X2")).unwrap();
        assert_eq!(s.discover(&display)["XAUTHORITY"], home.as_os_str());
        fs::remove_file(&home).unwrap();
        assert!(s.discover(&display).is_empty());
        file(home);
        drop(x);
        assert!(s.discover(&display).is_empty());
    }

    #[test]
    fn another_servers_cookie_is_excluded_regardless_of_process_order() {
        for server_pid in [10, 30] {
            let s = Session::new();
            let _x = UnixListener::bind(s.x11.join("X1")).unwrap();
            let home = file(s.home.join(".Xauthority"));
            let wrong = file(s.home.join("wrong"));
            let alias = s.runtime.join("alias");
            symlink(&s.home, &alias).unwrap();
            s.server(server_pid, "Xwayland", ":2", &wrong);
            s.process(
                20,
                "editor",
                &format!("DISPLAY=:1\0XAUTHORITY={}/wrong\0", alias.display()),
            );
            for env in [&[][..], &[("DISPLAY", ":1")][..]] {
                assert_eq!(s.discover(env)["XAUTHORITY"], home.as_os_str());
            }
            s.server(40, "X", ":1", &wrong);
            assert_eq!(
                s.discover(&[("DISPLAY", ":1")])["XAUTHORITY"],
                home.as_os_str()
            );
            s.process(
                50,
                "terminal",
                &format!("DISPLAY=:2\0XAUTHORITY={}\0", home.display()),
            );
            assert!(!s.discover(&[]).contains_key("XAUTHORITY"));
            assert!(s.discover(&[("DISPLAY", ":1")]).is_empty());
        }
    }

    #[test]
    fn a_later_client_exclusion_keeps_the_next_paired_cookie_eligible() {
        let s = Session::new();
        let _x = UnixListener::bind(s.x11.join("X1")).unwrap();
        let first = file(s.home.join("first"));
        let second = file(s.home.join("second"));
        for (pid, display, path) in [(20, ":1", &first), (21, ":1", &second), (22, ":2", &first)] {
            s.process(
                pid,
                "client",
                &format!("DISPLAY={display}\0XAUTHORITY={}\0", path.display()),
            );
        }
        assert_eq!(s.discover(&[])["XAUTHORITY"], second.as_os_str());
        assert_eq!(
            s.discover(&[("DISPLAY", ":1")])["XAUTHORITY"],
            second.as_os_str()
        );
    }

    #[test]
    fn explicit_x11_with_server_auth_never_reads_environ() {
        let s = Session::new();
        let auth = file(s.home.join("cookie"));
        s.server(20, "Xorg", ":1", &auth);
        let client = s.process(
            21,
            "editor",
            &format!("DISPLAY=:2\0XAUTHORITY={}\0", auth.display()),
        );
        let paths = [
            s.proc.join("20/environ"),
            client.join("environ"),
            file(client.join("cmdline")),
        ];
        let times = fs::FileTimes::new().set_accessed(SystemTime::UNIX_EPOCH);
        for path in &paths {
            fs::File::open(path).unwrap().set_times(times).unwrap();
        }
        let found = s.discover(&[("DISPLAY", ":1.0")]);
        assert_eq!(found, Env::from([("XAUTHORITY", auth.into())]));
        for path in paths {
            assert_eq!(
                fs::metadata(path).unwrap().accessed().unwrap(),
                SystemTime::UNIX_EPOCH
            );
        }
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
        let foreign = discover(s.root.path(), effective_uid().wrapping_add(1), |_| None);
        assert!(foreign.is_empty());
    }
}
