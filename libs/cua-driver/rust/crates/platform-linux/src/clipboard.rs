// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use clipboard_rs::{
    common::RustImage, Clipboard, ClipboardContent, ClipboardContext, ContentFormat,
};
use cua_driver_core::clipboard::ClipboardBackend;

use crate::clipboard_file;

const WL_CLIPBOARD_TIMEOUT: Duration = Duration::from_millis(1500);
const WL_POLL_INTERVAL: Duration = Duration::from_millis(5);
const DATA_CONTROL_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const DATA_CONTROL_POSITIVE_TTL: Duration = Duration::from_secs(30);
const DATA_CONTROL_NEGATIVE_TTL: Duration = Duration::from_secs(5);
const DATA_CONTROL_TRANSIENT_TTL: Duration = Duration::from_secs(2);
const PROC_READ_CAP: u64 = 64 * 1024;
const MAX_CLIPBOARD_BYTES: usize = 32 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;

const SESSION_COMMS: &[&str] = &[
    "gnome-shell",
    "kwin_wayland",
    "sway",
    "Hyprland",
    "hyprland",
    "niri",
    "labwc",
    "xdg-desktop-portal",
    "Xwayland",
];

const PREFERRED_TEXT_MIMES: &[&str] = &[
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ClipboardEnv {
    xdg_runtime_dir: Option<String>,
    wayland_display: Option<String>,
    display: Option<String>,
    xauthority: Option<String>,
}

impl ClipboardEnv {
    fn wayland_socket_path(&self) -> Option<PathBuf> {
        let wayland_display = self.wayland_display.as_deref().map(OsStr::new);
        let xdg_runtime_dir = self.xdg_runtime_dir.as_deref().map(OsStr::new);
        let path =
            crate::wayland_display::resolve_socket_path(false, wayland_display, xdg_runtime_dir)
                .ok()?;
        is_unix_socket(&path).then_some(path)
    }

    /// True only when the Wayland compositor advertises a headless clipboard
    /// protocol (`ext-data-control-v1` or `wlr-data-control-unstable-v1`).
    /// Compositors without `data-control` (such as GNOME Shell / Mutter) block
    /// `wl-copy`/`wl-paste` waiting for keyboard focus on a popup surface and
    /// bridge the session clipboard through Xwayland instead.
    fn has_wayland_data_control(&self) -> bool {
        self.wayland_socket_path()
            .is_some_and(|socket| wayland_supports_data_control(&socket))
    }
}

struct DataControlProbe {
    supported: bool,
    synced: bool,
}

impl wayland_client::Dispatch<wayland_client::protocol::wl_registry::WlRegistry, ()>
    for DataControlProbe
{
    fn event(
        state: &mut Self,
        _proxy: &wayland_client::protocol::wl_registry::WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _data: &(),
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_registry::Event::Global { interface, .. } = event {
            if matches!(
                interface.as_str(),
                "ext_data_control_manager_v1" | "zwlr_data_control_manager_v1"
            ) {
                state.supported = true;
            }
        }
    }
}

impl wayland_client::Dispatch<wayland_client::protocol::wl_callback::WlCallback, ()>
    for DataControlProbe
{
    fn event(
        state: &mut Self,
        _proxy: &wayland_client::protocol::wl_callback::WlCallback,
        _event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeOutcome {
    Supported,
    Unsupported,
    TransientFailure,
}

#[derive(Clone, Copy, Debug)]
struct DataControlCacheEntry {
    supported: bool,
    expires_at: Instant,
}

fn probe_wayland_data_control(socket_path: &Path, timeout: Duration) -> ProbeOutcome {
    let deadline = Instant::now() + timeout;
    let Ok(addr) = socket2::SockAddr::unix(socket_path) else {
        return ProbeOutcome::TransientFailure;
    };
    let Ok(socket) = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)
    else {
        return ProbeOutcome::TransientFailure;
    };
    if socket.connect_timeout(&addr, timeout).is_err() {
        return ProbeOutcome::TransientFailure;
    }
    let stream: UnixStream = socket.into();
    if stream.set_read_timeout(Some(timeout)).is_err()
        || stream.set_write_timeout(Some(timeout)).is_err()
    {
        return ProbeOutcome::TransientFailure;
    }
    let Ok(conn) = wayland_client::Connection::from_socket(stream) else {
        return ProbeOutcome::TransientFailure;
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let display = conn.display();
    display.get_registry(&qh, ());
    display.sync(&qh, ());

    let mut probe = DataControlProbe {
        supported: false,
        synced: false,
    };

    loop {
        if queue.dispatch_pending(&mut probe).is_err() {
            return ProbeOutcome::TransientFailure;
        }
        if probe.synced {
            return if probe.supported {
                ProbeOutcome::Supported
            } else {
                ProbeOutcome::Unsupported
            };
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return ProbeOutcome::TransientFailure;
        }
        if queue.flush().is_err() {
            return ProbeOutcome::TransientFailure;
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let fd = guard.connection_fd().as_raw_fd();
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: `pfd` points to a valid `libc::pollfd` for the duration of `poll`.
        let n = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return ProbeOutcome::TransientFailure;
        }
        if n == 0 {
            return ProbeOutcome::TransientFailure;
        }
        match guard.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return ProbeOutcome::TransientFailure,
        }
    }
}

fn wayland_supports_data_control_cached(
    cache: &Mutex<HashMap<PathBuf, DataControlCacheEntry>>,
    socket_path: &Path,
    positive_ttl: Duration,
    negative_ttl: Duration,
    transient_ttl: Duration,
    probe: impl FnOnce(&Path) -> ProbeOutcome,
) -> bool {
    let now = Instant::now();
    if let Some(entry) = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(socket_path)
        .copied()
    {
        if now < entry.expires_at {
            return entry.supported;
        }
    }

    let outcome = probe(socket_path);
    let finished = Instant::now();
    let (supported, ttl) = match outcome {
        ProbeOutcome::Supported => (true, positive_ttl),
        ProbeOutcome::Unsupported => (false, negative_ttl),
        ProbeOutcome::TransientFailure => (false, transient_ttl),
    };
    cache.lock().unwrap_or_else(|p| p.into_inner()).insert(
        socket_path.to_path_buf(),
        DataControlCacheEntry {
            supported,
            expires_at: finished + ttl,
        },
    );
    supported
}

fn wayland_supports_data_control(socket_path: &Path) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, DataControlCacheEntry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    wayland_supports_data_control_cached(
        cache,
        socket_path,
        DATA_CONTROL_POSITIVE_TTL,
        DATA_CONTROL_NEGATIVE_TTL,
        DATA_CONTROL_TRANSIENT_TTL,
        |path| probe_wayland_data_control(path, DATA_CONTROL_PROBE_TIMEOUT),
    )
}

#[derive(Debug, PartialEq, Eq)]
enum WlOutcome<T> {
    Ok(T),
    Empty,
    Unsupported,
    Err(String),
}

pub struct LinuxClipboard {
    context: Mutex<Option<ClipboardContext>>,
}

impl Default for LinuxClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxClipboard {
    pub fn new() -> Self {
        Self {
            context: Mutex::new(None),
        }
    }

    fn with_x11_context<T>(
        &self,
        op: impl FnOnce(&mut ClipboardContext) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut guard = self
            .context
            .lock()
            .map_err(|_| "clipboard lock was poisoned".to_owned())?;
        if guard.is_none() {
            let ctx = ClipboardContext::new().map_err(|error| error.to_string())?;
            *guard = Some(ctx);
        }
        let result = op(guard.as_mut().expect("initialized clipboard context"));
        if result.is_err() {
            // Never poison future operations with a stale or disconnected X11 context.
            *guard = None;
        }
        result
    }

    fn run_x11_with_fallback<T>(
        &self,
        env: &mut ClipboardEnv,
        process_display: Option<&str>,
        process_xauth: Option<&str>,
        context_op: impl FnOnce(&mut ClipboardContext) -> Result<T, String>,
        subprocess_op: impl FnOnce(&ClipboardEnv) -> Result<T, String>,
    ) -> Result<T, String> {
        if env.display.is_none() {
            fill_x11_fallback_env(env);
        }
        if process_display.is_some() {
            match self.with_x11_context(context_op) {
                Ok(value) => return Ok(value),
                Err(error) => {
                    if process_xauth.is_none() && env.xauthority.is_some() {
                        if let Ok(value) = subprocess_op(env) {
                            return Ok(value);
                        }
                    }
                    return Err(error);
                }
            }
        }
        if env.display.is_some() {
            return subprocess_op(env);
        }
        Err("no Wayland data-control clipboard or X11 DISPLAY available".to_owned())
    }
}

fn non_empty_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
}

fn current_uid() -> Option<u32> {
    std::fs::metadata("/proc/self").ok().map(|meta| meta.uid())
}

fn is_unix_socket(path: &Path) -> bool {
    std::fs::metadata(path)
        .ok()
        .is_some_and(|meta| meta.file_type().is_socket())
}

fn is_valid_xauthority_file(path: &Path, expected_uid: Option<u32>) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    if let Some(uid) = expected_uid {
        if meta.uid() != uid {
            return false;
        }
    }
    std::fs::File::open(path).is_ok()
}

fn read_proc_capped(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(PROC_READ_CAP).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn is_x_display_token(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix(':') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    rest.split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn parse_xserver_cmdline(cmdline: &[u8]) -> (Option<String>, Option<String>) {
    let args: Vec<&str> = cmdline
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .filter_map(|part| std::str::from_utf8(part).ok())
        .collect();
    let mut display = None;
    let mut xauth = None;
    let mut idx = 1;
    while idx < args.len() {
        let arg = args[idx];
        if arg == "-auth" {
            if let Some(&next) = args.get(idx + 1) {
                if !next.is_empty() {
                    xauth = Some(next.to_owned());
                }
                idx += 2;
                continue;
            }
        } else if display.is_none() && is_x_display_token(arg) {
            display = Some(arg.to_owned());
        }
        idx += 1;
    }
    (display, xauth)
}

fn x11_socket_path_in(socket_dir: &Path, display: &str) -> Option<PathBuf> {
    let trimmed = display.strip_prefix("unix").unwrap_or(display);
    let rest = trimmed.strip_prefix(':')?;
    let number = rest.split('.').next()?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(socket_dir.join(format!("X{number}")))
}

#[cfg(test)]
fn x11_socket_path(display: &str) -> Option<PathBuf> {
    x11_socket_path_in(Path::new("/tmp/.X11-unix"), display)
}

fn extract_env_vars(environ: &[u8]) -> ClipboardEnv {
    let mut out = ClipboardEnv::default();
    for entry in environ.split(|&b| b == 0) {
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = &entry[..eq];
        let Ok(val) = std::str::from_utf8(&entry[eq + 1..]) else {
            continue;
        };
        let val = val.trim();
        if val.is_empty() {
            continue;
        }
        match key {
            b"XDG_RUNTIME_DIR" if out.xdg_runtime_dir.is_none() => {
                out.xdg_runtime_dir = Some(val.to_owned());
            }
            b"WAYLAND_DISPLAY" if out.wayland_display.is_none() => {
                out.wayland_display = Some(val.to_owned());
            }
            b"DISPLAY" if out.display.is_none() => {
                out.display = Some(val.to_owned());
            }
            b"XAUTHORITY" if out.xauthority.is_none() => {
                out.xauthority = Some(val.to_owned());
            }
            _ => {}
        }
    }
    out
}

fn discover_wayland_socket_in_dir(runtime_dir: &Path) -> Option<String> {
    let preferred = runtime_dir.join("wayland-0");
    if is_unix_socket(&preferred) {
        return Some("wayland-0".to_owned());
    }
    let mut candidates: Vec<(u32, String)> = std::fs::read_dir(runtime_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_socket() {
                return None;
            }
            let name = entry.file_name().into_string().ok()?;
            let suffix = name.strip_prefix("wayland-")?;
            let index = suffix.parse::<u32>().ok()?;
            Some((index, name))
        })
        .collect();
    candidates.sort_by_key(|(index, _)| *index);
    candidates.into_iter().next().map(|(_, name)| name)
}

fn sorted_proc_pids(proc_root: &Path) -> Vec<PathBuf> {
    let Ok(proc_dir) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut pids: Vec<(u32, PathBuf)> = proc_dir
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let pid = name.to_str()?.parse::<u32>().ok()?;
            Some((pid, entry.path()))
        })
        .collect();
    pids.sort_by_key(|(pid, _)| *pid);
    pids.into_iter().map(|(_, path)| path).collect()
}

fn scan_proc_env(
    env: &mut ClipboardEnv,
    uid: Option<u32>,
    proc_root: &Path,
    x11_socket_dir: &Path,
    discover_wayland: bool,
    discover_x11: bool,
) {
    let Some(expected_uid) = uid else {
        return;
    };
    for pid_dir in sorted_proc_pids(proc_root) {
        let Ok(meta) = std::fs::metadata(&pid_dir) else {
            continue;
        };
        if meta.uid() != expected_uid {
            continue;
        }
        let Ok(comm_raw) = std::fs::read_to_string(pid_dir.join("comm")) else {
            continue;
        };
        let comm = comm_raw.trim();

        if discover_x11 && matches!(comm, "Xwayland" | "Xorg" | "X") {
            if let Some(cmdline) = read_proc_capped(&pid_dir.join("cmdline")) {
                let (disp, auth) = parse_xserver_cmdline(&cmdline);
                if env.display.is_none() {
                    if let Some(d) = disp {
                        if x11_socket_path_in(x11_socket_dir, &d)
                            .is_some_and(|sock| is_unix_socket(&sock))
                        {
                            env.display = Some(d);
                        }
                    }
                }
                if env.xauthority.is_none() {
                    if let Some(a) = auth {
                        if is_valid_xauthority_file(Path::new(&a), uid) {
                            env.xauthority = Some(a);
                        }
                    }
                }
            }
        }

        if SESSION_COMMS.contains(&comm) {
            if let Some(raw_env) = read_proc_capped(&pid_dir.join("environ")) {
                let found = extract_env_vars(&raw_env);
                if env.xdg_runtime_dir.is_none() {
                    if let Some(dir) = found.xdg_runtime_dir {
                        if std::fs::symlink_metadata(&dir)
                            .ok()
                            .is_some_and(|m| m.is_dir() && m.uid() == expected_uid)
                        {
                            env.xdg_runtime_dir = Some(dir);
                        }
                    }
                }
                if discover_wayland && env.wayland_display.is_none() {
                    if let Some(wayland) = found.wayland_display {
                        let valid_socket = crate::wayland_display::resolve_socket_path(
                            false,
                            Some(OsStr::new(&wayland)),
                            env.xdg_runtime_dir.as_deref().map(OsStr::new),
                        )
                        .ok()
                        .is_some_and(|sock| is_unix_socket(&sock));
                        if valid_socket {
                            env.wayland_display = Some(wayland);
                        }
                    }
                }
                if discover_x11 && env.display.is_none() {
                    if let Some(d) = found.display {
                        if x11_socket_path_in(x11_socket_dir, &d)
                            .is_some_and(|sock| is_unix_socket(&sock))
                        {
                            env.display = Some(d);
                        }
                    }
                }
                if discover_x11 && env.xauthority.is_none() {
                    if let Some(a) = found.xauthority {
                        if is_valid_xauthority_file(Path::new(&a), uid) {
                            env.xauthority = Some(a);
                        }
                    }
                }
            }
        }

        let wayland_done =
            !discover_wayland || (env.wayland_display.is_some() && env.xdg_runtime_dir.is_some());
        let x11_done = !discover_x11 || (env.display.is_some() && env.xauthority.is_some());
        if wayland_done && x11_done {
            break;
        }
    }
}

fn fill_x11_fallback_env_in(
    env: &mut ClipboardEnv,
    uid: Option<u32>,
    proc_root: &Path,
    x11_socket_dir: &Path,
    home: Option<&Path>,
) {
    if env.display.is_none() || env.xauthority.is_none() {
        scan_proc_env(env, uid, proc_root, x11_socket_dir, false, true);
    }
    if env.display.is_none() && is_unix_socket(&x11_socket_dir.join("X0")) {
        env.display = Some(":0".to_owned());
    }
    if env.xauthority.is_none() {
        if let Some(runtime_dir) = env.xdg_runtime_dir.as_deref() {
            env.xauthority = discover_runtime_xauthority(Path::new(runtime_dir), uid);
        }
    }
    if env.xauthority.is_none() {
        if let Some(home_dir) = home {
            let fallback = home_dir.join(".Xauthority");
            if is_valid_xauthority_file(&fallback, uid) {
                env.xauthority = Some(fallback.to_string_lossy().into_owned());
            }
        }
    }
}

fn fill_x11_fallback_env(env: &mut ClipboardEnv) {
    let home = non_empty_var("HOME").map(PathBuf::from);
    fill_x11_fallback_env_in(
        env,
        current_uid(),
        Path::new("/proc"),
        Path::new("/tmp/.X11-unix"),
        home.as_deref(),
    );
}

fn discover_clipboard_env_in(
    mut env: ClipboardEnv,
    uid: Option<u32>,
    proc_root: &Path,
    run_user_root: &Path,
    x11_socket_dir: &Path,
    home: Option<&Path>,
) -> ClipboardEnv {
    if env.xdg_runtime_dir.is_none() {
        if let Some(uid) = uid {
            let candidate = run_user_root.join(uid.to_string());
            if std::fs::symlink_metadata(&candidate)
                .ok()
                .is_some_and(|meta| meta.is_dir() && meta.uid() == uid)
            {
                env.xdg_runtime_dir = Some(candidate.to_string_lossy().into_owned());
            }
        }
    }

    // Explicit X11 session (`DISPLAY` set, `WAYLAND_DISPLAY` unset):
    // respect X11 (e.g. `xvfb-run :99` or SSH X11 forwarding) without scanning
    // `/proc` or hijacking to a host `wayland-*` socket.
    if env.display.is_some() && env.wayland_display.is_none() {
        if env.xauthority.is_none() {
            if let Some(runtime_dir) = env.xdg_runtime_dir.as_deref() {
                env.xauthority = discover_runtime_xauthority(Path::new(runtime_dir), uid);
            }
        }
        if env.xauthority.is_none() {
            if let Some(home_dir) = home {
                let fallback = home_dir.join(".Xauthority");
                if is_valid_xauthority_file(&fallback, uid) {
                    env.xauthority = Some(fallback.to_string_lossy().into_owned());
                }
            }
        }
        return env;
    }

    // Explicit Wayland session (`WAYLAND_DISPLAY` set): skip `/proc` whenever
    // the required runtime dir (or an absolute Wayland socket path) is present.
    if let Some(wayland) = env.wayland_display.as_deref() {
        let needs_runtime_dir = env.xdg_runtime_dir.is_none() && !Path::new(wayland).is_absolute();
        if needs_runtime_dir {
            scan_proc_env(&mut env, uid, proc_root, x11_socket_dir, false, false);
        }
        return env;
    }

    // Neither `WAYLAND_DISPLAY` nor `DISPLAY` is set (e.g. systemd user service
    // or headless daemon): auto-discover from same-user processes and runtime dir.
    scan_proc_env(&mut env, uid, proc_root, x11_socket_dir, true, true);

    if env.wayland_display.is_none() {
        if let Some(runtime_dir) = env.xdg_runtime_dir.as_deref() {
            env.wayland_display = discover_wayland_socket_in_dir(Path::new(runtime_dir));
        }
    }

    if env.display.is_none() && is_unix_socket(&x11_socket_dir.join("X0")) {
        env.display = Some(":0".to_owned());
    }

    if env.xauthority.is_none() {
        if let Some(runtime_dir) = env.xdg_runtime_dir.as_deref() {
            env.xauthority = discover_runtime_xauthority(Path::new(runtime_dir), uid);
        }
    }

    if env.xauthority.is_none() {
        if let Some(home_dir) = home {
            let fallback = home_dir.join(".Xauthority");
            if is_valid_xauthority_file(&fallback, uid) {
                env.xauthority = Some(fallback.to_string_lossy().into_owned());
            }
        }
    }

    env
}

fn discover_clipboard_env() -> ClipboardEnv {
    let initial = ClipboardEnv {
        xdg_runtime_dir: non_empty_var("XDG_RUNTIME_DIR"),
        wayland_display: non_empty_var("WAYLAND_DISPLAY"),
        display: non_empty_var("DISPLAY"),
        xauthority: non_empty_var("XAUTHORITY"),
    };
    let home = non_empty_var("HOME").map(PathBuf::from);
    discover_clipboard_env_in(
        initial,
        current_uid(),
        Path::new("/proc"),
        Path::new("/run/user"),
        Path::new("/tmp/.X11-unix"),
        home.as_deref(),
    )
}

fn discover_runtime_xauthority(runtime_dir: &Path, uid: Option<u32>) -> Option<String> {
    let entries = std::fs::read_dir(runtime_dir).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !(name_str.starts_with(".mutter-Xwaylandauth.") || name_str.starts_with("xauth_")) {
            continue;
        }
        let path = entry.path();
        if !is_valid_xauthority_file(&path, uid) {
            continue;
        }
        let mtime = std::fs::symlink_metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best
            .as_ref()
            .is_none_or(|(prev_mtime, prev_path)| (mtime, &path) >= (*prev_mtime, prev_path))
        {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, path)| path.to_string_lossy().into_owned())
}

fn apply_wayland_env(cmd: &mut Command, env: &ClipboardEnv) {
    if let Some(dir) = &env.xdg_runtime_dir {
        cmd.env("XDG_RUNTIME_DIR", dir);
    }
    if let Some(wayland) = &env.wayland_display {
        cmd.env("WAYLAND_DISPLAY", wayland);
    }
}

fn apply_x11_env(cmd: &mut Command, env: &ClipboardEnv) {
    if let Some(dir) = &env.xdg_runtime_dir {
        cmd.env("XDG_RUNTIME_DIR", dir);
    }
    if let Some(display) = &env.display {
        cmd.env("DISPLAY", display);
    }
    if let Some(xauth) = &env.xauthority {
        cmd.env("XAUTHORITY", xauth);
    }
}

fn kill_pgid(pgid: u32) {
    if let Ok(pgid) = i32::try_from(pgid) {
        if pgid > 1 {
            // SAFETY: `cmd.process_group(0)` placed `child` as leader of `pgid`;
            // negative pid sends SIGKILL to the entire isolated process group.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

fn kill_process_group(child: &mut Child) {
    kill_pgid(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    // SAFETY: `fcntl(F_GETFL/F_SETFL)` on a valid owned pipe fd.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `flags` came from `F_GETFL` on `fd`.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

struct BoundedPipe<R: Read + AsRawFd> {
    reader: R,
    buf: Vec<u8>,
    cap: usize,
    eof: bool,
}

impl<R: Read + AsRawFd> BoundedPipe<R> {
    fn new(reader: R, cap: usize) -> Self {
        let _ = set_nonblocking(reader.as_raw_fd());
        Self {
            reader,
            buf: Vec::new(),
            cap,
            eof: false,
        }
    }

    fn raw_fd(&self) -> RawFd {
        self.reader.as_raw_fd()
    }

    fn drain(&mut self) {
        if self.eof {
            return;
        }
        let mut chunk = [0u8; 8192];
        loop {
            match self.reader.read(&mut chunk) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    let remaining = self.cap.saturating_sub(self.buf.len());
                    let take = n.min(remaining);
                    if take > 0 {
                        self.buf.extend_from_slice(&chunk[..take]);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.eof = true;
                    break;
                }
            }
        }
    }
}

fn poll_fds(fds: &[RawFd], wait: Duration) {
    if fds.is_empty() {
        std::thread::sleep(wait);
        return;
    }
    let mut pollfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let timeout_ms = wait.as_millis().clamp(1, i32::MAX as u128) as i32;
    // SAFETY: `pollfds` is a valid contiguous slice of `libc::pollfd`.
    let _ = unsafe {
        libc::poll(
            pollfds.as_mut_ptr(),
            pollfds.len() as libc::nfds_t,
            timeout_ms,
        )
    };
}

enum DetachedCopyResult {
    NotFound,
    SpawnErr(String),
    Exited {
        status: ExitStatus,
        stderr: String,
        write_error: Option<std::io::Error>,
    },
    TimedOut,
    WaitErr(String),
}

fn run_detached_copy(
    program: &str,
    args: &[&str],
    payload: &[u8],
    apply_env: impl FnOnce(&mut Command),
    timeout: Duration,
) -> DetachedCopyResult {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);
    apply_env(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return DetachedCopyResult::NotFound;
        }
        Err(error) => {
            return DetachedCopyResult::SpawnErr(format!("failed to spawn {program}: {error}"));
        }
    };

    let pgid = child.id();
    let stdin = child.stdin.take();
    let mut stderr_pipe = child
        .stderr
        .take()
        .map(|pipe| BoundedPipe::new(pipe, MAX_STDERR_BYTES));

    let payload_owned = payload.to_vec();
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        if let Some(mut stdin) = stdin {
            stdin.write_all(&payload_owned)?;
            // Drop stdin immediately so the child sees EOF, binds selection, forks, and exits.
        }
        Ok(())
    });

    let deadline = Instant::now() + timeout;
    let waited = loop {
        if let Some(ref mut err_pipe) = stderr_pipe {
            err_pipe.drain();
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(ref mut err_pipe) = stderr_pipe {
                    err_pipe.drain();
                }
                break Ok(Some(status));
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    kill_process_group(&mut child);
                    if let Some(ref mut err_pipe) = stderr_pipe {
                        err_pipe.drain();
                    }
                    break Ok(None);
                }
                let remaining = deadline.saturating_duration_since(now);
                let wait = remaining.min(WL_POLL_INTERVAL);
                let fds: Vec<RawFd> = stderr_pipe
                    .as_ref()
                    .filter(|pipe| !pipe.eof)
                    .map(BoundedPipe::raw_fd)
                    .into_iter()
                    .collect();
                poll_fds(&fds, wait);
            }
            Err(error) => {
                kill_process_group(&mut child);
                break Err(error.to_string());
            }
        }
    };

    match waited {
        Ok(Some(status)) => {
            if !status.success() {
                kill_pgid(pgid);
                if let Some(ref mut err_pipe) = stderr_pipe {
                    err_pipe.drain();
                }
            }
            // Drop stderr immediately so a resident background daemon keeping
            // inherited FDs open cannot block completion.
            let stderr = stderr_pipe
                .map(|pipe| String::from_utf8_lossy(&pipe.buf).into_owned())
                .unwrap_or_default();
            let write_error = writer
                .join()
                .ok()
                .and_then(Result::err)
                .filter(|err| err.kind() != std::io::ErrorKind::BrokenPipe);
            DetachedCopyResult::Exited {
                status,
                stderr,
                write_error,
            }
        }
        Ok(None) => {
            let _ = writer.join();
            DetachedCopyResult::TimedOut
        }
        Err(error) => {
            let _ = writer.join();
            DetachedCopyResult::WaitErr(error)
        }
    }
}

enum BoundedPasteResult {
    NotFound,
    SpawnErr(String),
    Exited {
        status: ExitStatus,
        stdout: Vec<u8>,
        stderr: String,
    },
    TimedOut,
    WaitErr(String),
}

fn run_bounded_paste(
    program: &str,
    args: &[&str],
    apply_env: impl FnOnce(&mut Command),
    timeout: Duration,
    max_stdout_bytes: usize,
) -> BoundedPasteResult {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    apply_env(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return BoundedPasteResult::NotFound;
        }
        Err(error) => {
            return BoundedPasteResult::SpawnErr(format!("failed to spawn {program}: {error}"));
        }
    };

    let pgid = child.id();
    let mut stdout_pipe = child
        .stdout
        .take()
        .map(|pipe| BoundedPipe::new(pipe, max_stdout_bytes));
    let mut stderr_pipe = child
        .stderr
        .take()
        .map(|pipe| BoundedPipe::new(pipe, MAX_STDERR_BYTES));

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(ref mut out_pipe) = stdout_pipe {
            out_pipe.drain();
        }
        if let Some(ref mut err_pipe) = stderr_pipe {
            err_pipe.drain();
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(ref mut out_pipe) = stdout_pipe {
                    out_pipe.drain();
                }
                if let Some(ref mut err_pipe) = stderr_pipe {
                    err_pipe.drain();
                }
                let lingering = stdout_pipe.as_ref().is_some_and(|p| !p.eof)
                    || stderr_pipe.as_ref().is_some_and(|p| !p.eof);
                if lingering {
                    // Kill any descendant holding inherited pipe FDs open so it
                    // neither leaks nor hangs subsequent operations.
                    kill_pgid(pgid);
                }
                return BoundedPasteResult::Exited {
                    status,
                    stdout: stdout_pipe.map(|p| p.buf).unwrap_or_default(),
                    stderr: stderr_pipe
                        .map(|p| String::from_utf8_lossy(&p.buf).into_owned())
                        .unwrap_or_default(),
                };
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    kill_process_group(&mut child);
                    return BoundedPasteResult::TimedOut;
                }
                let remaining = deadline.saturating_duration_since(now);
                let wait = remaining.min(WL_POLL_INTERVAL);
                let mut fds = Vec::with_capacity(2);
                if let Some(ref out_pipe) = stdout_pipe {
                    if !out_pipe.eof {
                        fds.push(out_pipe.raw_fd());
                    }
                }
                if let Some(ref err_pipe) = stderr_pipe {
                    if !err_pipe.eof {
                        fds.push(err_pipe.raw_fd());
                    }
                }
                poll_fds(&fds, wait);
            }
            Err(error) => {
                kill_process_group(&mut child);
                return BoundedPasteResult::WaitErr(error.to_string());
            }
        }
    }
}

fn is_wayland_unsupported_stderr(lower: &str) -> bool {
    lower.contains("not support")
        || lower.contains("doesn't seem to support")
        || lower.contains("doesn't support")
        || lower.contains("data-control")
        || lower.contains("data_control")
        || lower.contains("failed to connect to a wayland server")
        || lower.contains("cannot connect to a wayland server")
}

fn classify_wl_copy_failure(stderr: &str, status: ExitStatus) -> WlOutcome<()> {
    let lower = stderr.to_ascii_lowercase();
    if is_wayland_unsupported_stderr(&lower) {
        return WlOutcome::Unsupported;
    }
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        WlOutcome::Err(format!("wl-copy exited with status {status}"))
    } else {
        WlOutcome::Err(trimmed.to_owned())
    }
}

/// Write bytes to the Wayland clipboard using `wl-copy` with detached `stdout`,
/// bounded non-blocking `stderr`, an async stdin writer thread, and its own
/// process group.
///
/// `wl-copy` forks a resident background process to serve Wayland selection
/// requests until another client takes ownership; detaching stdout and reading
/// stderr non-blockingly ensures neither `cua-driver`'s MCP stdio transport nor
/// a pipe wait can hang on the background selection owner, while writing stdin
/// concurrently prevents deadlocks on payloads larger than the 64 KiB pipe
/// buffer.
fn wl_copy_with(
    program: &str,
    mime: &str,
    payload: &[u8],
    env: &ClipboardEnv,
    timeout: Duration,
) -> WlOutcome<()> {
    match run_detached_copy(
        program,
        &["--type", mime],
        payload,
        |cmd| apply_wayland_env(cmd, env),
        timeout,
    ) {
        DetachedCopyResult::NotFound => WlOutcome::Unsupported,
        DetachedCopyResult::SpawnErr(error) => WlOutcome::Err(error),
        DetachedCopyResult::Exited {
            status,
            stderr,
            write_error,
        } => {
            if status.success() {
                if let Some(error) = write_error {
                    WlOutcome::Err(format!("failed writing to wl-copy stdin: {error}"))
                } else {
                    WlOutcome::Ok(())
                }
            } else {
                classify_wl_copy_failure(&stderr, status)
            }
        }
        DetachedCopyResult::TimedOut => {
            WlOutcome::Err("wl-copy timed out waiting for Wayland selection".to_owned())
        }
        DetachedCopyResult::WaitErr(error) => WlOutcome::Err(error),
    }
}

fn classify_wl_paste_failure(stderr: &str) -> WlOutcome<Vec<u8>> {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("nothing is copied")
        || lower.contains("no selection")
        || lower.contains("clipboard is empty")
        || lower.contains("no suitable type of content copied")
    {
        return WlOutcome::Empty;
    }
    if is_wayland_unsupported_stderr(&lower) {
        return WlOutcome::Unsupported;
    }
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        WlOutcome::Err("wl-paste exited with non-zero status".to_owned())
    } else {
        WlOutcome::Err(trimmed.to_owned())
    }
}

fn wl_paste_with_cap(
    program: &str,
    args: &[&str],
    env: &ClipboardEnv,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> WlOutcome<Vec<u8>> {
    match run_bounded_paste(
        program,
        args,
        |cmd| apply_wayland_env(cmd, env),
        timeout,
        max_stdout_bytes,
    ) {
        BoundedPasteResult::NotFound => WlOutcome::Unsupported,
        BoundedPasteResult::SpawnErr(error) => WlOutcome::Err(error),
        BoundedPasteResult::Exited {
            status,
            stdout,
            stderr,
        } => {
            if status.success() {
                WlOutcome::Ok(stdout)
            } else {
                classify_wl_paste_failure(&stderr)
            }
        }
        BoundedPasteResult::TimedOut => {
            WlOutcome::Err("wl-paste timed out reading Wayland selection".to_owned())
        }
        BoundedPasteResult::WaitErr(error) => WlOutcome::Err(error),
    }
}

fn wl_paste_with(
    program: &str,
    args: &[&str],
    env: &ClipboardEnv,
    timeout: Duration,
) -> WlOutcome<Vec<u8>> {
    wl_paste_with_cap(program, args, env, timeout, MAX_CLIPBOARD_BYTES)
}

fn classify_x11_paste_failure(
    program: &str,
    stderr: &str,
    status: ExitStatus,
) -> WlOutcome<Vec<u8>> {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("not available")
        || lower.contains("nothing is copied")
        || lower.contains("no selection")
        || lower.contains("clipboard is empty")
    {
        return WlOutcome::Empty;
    }
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        WlOutcome::Err(format!("{program} exited with status {status}"))
    } else {
        WlOutcome::Err(trimmed.to_owned())
    }
}

fn x11_paste_with(
    program: &str,
    args: &[&str],
    env: &ClipboardEnv,
    timeout: Duration,
) -> WlOutcome<Vec<u8>> {
    match run_bounded_paste(
        program,
        args,
        |cmd| apply_x11_env(cmd, env),
        timeout,
        MAX_CLIPBOARD_BYTES,
    ) {
        BoundedPasteResult::NotFound => WlOutcome::Unsupported,
        BoundedPasteResult::SpawnErr(error) => WlOutcome::Err(error),
        BoundedPasteResult::Exited {
            status,
            stdout,
            stderr,
        } => {
            if status.success() {
                WlOutcome::Ok(stdout)
            } else {
                classify_x11_paste_failure(program, &stderr, status)
            }
        }
        BoundedPasteResult::TimedOut => {
            WlOutcome::Err(format!("{program} timed out reading X11 selection"))
        }
        BoundedPasteResult::WaitErr(error) => WlOutcome::Err(error),
    }
}

fn x11_copy_with(
    program: &str,
    args: &[&str],
    payload: &[u8],
    env: &ClipboardEnv,
    timeout: Duration,
) -> WlOutcome<()> {
    match run_detached_copy(
        program,
        args,
        payload,
        |cmd| apply_x11_env(cmd, env),
        timeout,
    ) {
        DetachedCopyResult::NotFound => WlOutcome::Unsupported,
        DetachedCopyResult::SpawnErr(error) => WlOutcome::Err(error),
        DetachedCopyResult::Exited {
            status,
            stderr,
            write_error,
        } => {
            if status.success() {
                if let Some(error) = write_error {
                    WlOutcome::Err(format!("failed writing to {program} stdin: {error}"))
                } else {
                    WlOutcome::Ok(())
                }
            } else {
                let trimmed = stderr.trim();
                if trimmed.is_empty() {
                    WlOutcome::Err(format!("{program} exited with status {status}"))
                } else {
                    WlOutcome::Err(trimmed.to_owned())
                }
            }
        }
        DetachedCopyResult::TimedOut => {
            WlOutcome::Err(format!("{program} timed out waiting for X11 selection"))
        }
        DetachedCopyResult::WaitErr(error) => WlOutcome::Err(error),
    }
}

fn missing_x11_tool_error(env: &ClipboardEnv, needs_xclip_only: bool) -> String {
    let display = env.display.as_deref().unwrap_or("<unknown>");
    if needs_xclip_only {
        format!(
            "DISPLAY is not set in the process environment; install `xclip` (or export DISPLAY={display}) for X11 binary clipboard access"
        )
    } else {
        format!(
            "DISPLAY is not set in the process environment; install `xclip` or `xsel` (or export DISPLAY={display}) for X11 clipboard access"
        )
    }
}

fn x11_subprocess_available_formats(env: &ClipboardEnv) -> Result<Vec<String>, String> {
    match x11_paste_with(
        "xclip",
        &["-selection", "clipboard", "-o", "-t", "TARGETS"],
        env,
        WL_CLIPBOARD_TIMEOUT,
    ) {
        WlOutcome::Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            Ok(deduplicate_formats(&text))
        }
        WlOutcome::Empty => Ok(Vec::new()),
        WlOutcome::Err(err) => Err(err),
        WlOutcome::Unsupported => match x11_paste_with(
            "xsel",
            &["--clipboard", "--output"],
            env,
            WL_CLIPBOARD_TIMEOUT,
        ) {
            WlOutcome::Ok(bytes) if bytes.is_empty() => Ok(Vec::new()),
            WlOutcome::Ok(_) => Ok(vec!["text/plain;charset=utf-8".to_owned()]),
            WlOutcome::Empty => Ok(Vec::new()),
            WlOutcome::Err(err) => Err(err),
            WlOutcome::Unsupported => Err(missing_x11_tool_error(env, false)),
        },
    }
}

fn x11_subprocess_read_text(env: &ClipboardEnv) -> Result<Option<String>, String> {
    match x11_paste_with(
        "xclip",
        &["-selection", "clipboard", "-o", "-t", "TARGETS"],
        env,
        WL_CLIPBOARD_TIMEOUT,
    ) {
        WlOutcome::Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let formats = deduplicate_formats(&text);
            let Some(mime) = select_text_mime(&formats) else {
                return Ok(None);
            };
            match x11_paste_with(
                "xclip",
                &["-selection", "clipboard", "-o", "-t", mime],
                env,
                WL_CLIPBOARD_TIMEOUT,
            ) {
                WlOutcome::Ok(data) => Ok(Some(String::from_utf8_lossy(&data).into_owned())),
                WlOutcome::Empty => Ok(None),
                WlOutcome::Err(err) => Err(err),
                WlOutcome::Unsupported => Err(missing_x11_tool_error(env, false)),
            }
        }
        WlOutcome::Empty => Ok(None),
        WlOutcome::Err(err) => Err(err),
        WlOutcome::Unsupported => match x11_paste_with(
            "xsel",
            &["--clipboard", "--output"],
            env,
            WL_CLIPBOARD_TIMEOUT,
        ) {
            WlOutcome::Ok(bytes) if bytes.is_empty() => Ok(None),
            WlOutcome::Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
            WlOutcome::Empty => Ok(None),
            WlOutcome::Err(err) => Err(err),
            WlOutcome::Unsupported => Err(missing_x11_tool_error(env, false)),
        },
    }
}

fn x11_subprocess_write_text(text: &str, env: &ClipboardEnv) -> Result<(), String> {
    match x11_copy_with(
        "xclip",
        &["-selection", "clipboard", "-i", "-t", "UTF8_STRING"],
        text.as_bytes(),
        env,
        WL_CLIPBOARD_TIMEOUT,
    ) {
        WlOutcome::Ok(()) | WlOutcome::Empty => Ok(()),
        WlOutcome::Err(err) => Err(err),
        WlOutcome::Unsupported => match x11_copy_with(
            "xsel",
            &["--clipboard", "--input"],
            text.as_bytes(),
            env,
            WL_CLIPBOARD_TIMEOUT,
        ) {
            WlOutcome::Ok(()) | WlOutcome::Empty => Ok(()),
            WlOutcome::Err(err) => Err(err),
            WlOutcome::Unsupported => Err(missing_x11_tool_error(env, false)),
        },
    }
}

fn x11_subprocess_write_mime(mime: &str, payload: &[u8], env: &ClipboardEnv) -> Result<(), String> {
    match x11_copy_with(
        "xclip",
        &["-selection", "clipboard", "-i", "-t", mime],
        payload,
        env,
        WL_CLIPBOARD_TIMEOUT,
    ) {
        WlOutcome::Ok(()) | WlOutcome::Empty => Ok(()),
        WlOutcome::Err(err) => Err(err),
        WlOutcome::Unsupported => Err(missing_x11_tool_error(env, true)),
    }
}

fn deduplicate_formats(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut formats = Vec::new();
    for line in raw.lines() {
        let item = line.trim();
        if !item.is_empty() && seen.insert(item.to_owned()) {
            formats.push(item.to_owned());
        }
    }
    formats
}

fn select_text_mime(formats: &[String]) -> Option<&str> {
    for &preferred in PREFERRED_TEXT_MIMES {
        if let Some(found) = formats.iter().find(|item| item.as_str() == preferred) {
            return Some(found.as_str());
        }
    }
    formats
        .iter()
        .find(|item| item.starts_with("text/plain"))
        .map(String::as_str)
}

fn wl_available_formats(env: &ClipboardEnv) -> WlOutcome<Vec<String>> {
    match wl_paste_with("wl-paste", &["--list-types"], env, WL_CLIPBOARD_TIMEOUT) {
        WlOutcome::Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            WlOutcome::Ok(deduplicate_formats(&text))
        }
        WlOutcome::Empty => WlOutcome::Ok(Vec::new()),
        WlOutcome::Unsupported => WlOutcome::Unsupported,
        WlOutcome::Err(err) => WlOutcome::Err(err),
    }
}

fn absolute_existing_file(path: &str) -> Result<PathBuf, String> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err("clipboard file paths must be absolute".into());
    }
    let canonical = path.canonicalize().map_err(|error| error.to_string())?;
    if !canonical.is_file() {
        return Err("clipboard path must identify an existing file".into());
    }
    Ok(canonical)
}

fn encode_image_as_png(path: &Path) -> Result<Vec<u8>, String> {
    let decoded = image::open(path).map_err(|error| error.to_string())?;
    let mut png = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(png)
}

impl ClipboardBackend for LinuxClipboard {
    fn available_formats(&self) -> Result<Vec<String>, String> {
        let process_display = non_empty_var("DISPLAY");
        let process_xauth = non_empty_var("XAUTHORITY");
        let mut env = discover_clipboard_env();
        if env.has_wayland_data_control() {
            match wl_available_formats(&env) {
                WlOutcome::Ok(formats) => return Ok(formats),
                WlOutcome::Empty => return Ok(Vec::new()),
                WlOutcome::Err(error) => return Err(error),
                WlOutcome::Unsupported => {}
            }
        }
        self.run_x11_with_fallback(
            &mut env,
            process_display.as_deref(),
            process_xauth.as_deref(),
            |ctx| ctx.available_formats().map_err(|e| e.to_string()),
            x11_subprocess_available_formats,
        )
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        let process_display = non_empty_var("DISPLAY");
        let process_xauth = non_empty_var("XAUTHORITY");
        let mut env = discover_clipboard_env();
        if env.has_wayland_data_control() {
            match wl_available_formats(&env) {
                WlOutcome::Ok(formats) => {
                    let Some(mime) = select_text_mime(&formats) else {
                        return Ok(None);
                    };
                    match wl_paste_with(
                        "wl-paste",
                        &["--no-newline", "--type", mime],
                        &env,
                        WL_CLIPBOARD_TIMEOUT,
                    ) {
                        WlOutcome::Ok(bytes) => {
                            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
                        }
                        WlOutcome::Empty => return Ok(None),
                        WlOutcome::Err(error) => return Err(error),
                        WlOutcome::Unsupported => {}
                    }
                }
                WlOutcome::Empty => return Ok(None),
                WlOutcome::Err(error) => return Err(error),
                WlOutcome::Unsupported => {}
            }
        }
        self.run_x11_with_fallback(
            &mut env,
            process_display.as_deref(),
            process_xauth.as_deref(),
            |ctx| {
                if ctx.has(ContentFormat::Text) {
                    ctx.get_text().map(Some).map_err(|e| e.to_string())
                } else {
                    Ok(None)
                }
            },
            x11_subprocess_read_text,
        )
    }

    fn write_text(&self, text: String) -> Result<(), String> {
        let process_display = non_empty_var("DISPLAY");
        let process_xauth = non_empty_var("XAUTHORITY");
        let mut env = discover_clipboard_env();
        if env.has_wayland_data_control() {
            match wl_copy_with(
                "wl-copy",
                "text/plain;charset=utf-8",
                text.as_bytes(),
                &env,
                WL_CLIPBOARD_TIMEOUT,
            ) {
                WlOutcome::Ok(()) | WlOutcome::Empty => return Ok(()),
                WlOutcome::Err(error) => return Err(error),
                WlOutcome::Unsupported => {}
            }
        }
        let fallback_text = text.clone();
        self.run_x11_with_fallback(
            &mut env,
            process_display.as_deref(),
            process_xauth.as_deref(),
            |ctx| ctx.set_text(text).map_err(|e| e.to_string()),
            |resolved| x11_subprocess_write_text(&fallback_text, resolved),
        )
    }

    fn write_image(&self, absolute_path: &str) -> Result<(), String> {
        let path = absolute_existing_file(absolute_path)?;
        let process_display = non_empty_var("DISPLAY");
        let process_xauth = non_empty_var("XAUTHORITY");
        let mut env = discover_clipboard_env();
        let mut encoded_png: Option<Vec<u8>> = None;
        if env.has_wayland_data_control() {
            let png = encode_image_as_png(&path)?;
            match wl_copy_with("wl-copy", "image/png", &png, &env, WL_CLIPBOARD_TIMEOUT) {
                WlOutcome::Ok(()) | WlOutcome::Empty => return Ok(()),
                WlOutcome::Err(error) => return Err(error),
                WlOutcome::Unsupported => {
                    encoded_png = Some(png);
                }
            }
        }
        self.run_x11_with_fallback(
            &mut env,
            process_display.as_deref(),
            process_xauth.as_deref(),
            |ctx| {
                let image = clipboard_rs::RustImageData::from_path(&path.to_string_lossy())
                    .map_err(|e| e.to_string())?;
                ctx.set_image(image).map_err(|e| e.to_string())
            },
            |resolved| {
                let png = match encoded_png {
                    Some(bytes) => bytes,
                    None => encode_image_as_png(&path)?,
                };
                x11_subprocess_write_mime("image/png", &png, resolved)
            },
        )
    }

    fn write_file_url(&self, absolute_path: &str) -> Result<(), String> {
        let path = absolute_existing_file(absolute_path)?;
        let process_display = non_empty_var("DISPLAY");
        let process_xauth = non_empty_var("XAUTHORITY");
        let mut env = discover_clipboard_env();
        if env.has_wayland_data_control() {
            let uri = url::Url::from_file_path(&path)
                .map_err(|()| "failed to format clipboard file URL".to_owned())?;
            let payload = format!("{uri}\r\n");
            match wl_copy_with(
                "wl-copy",
                "text/uri-list",
                payload.as_bytes(),
                &env,
                WL_CLIPBOARD_TIMEOUT,
            ) {
                WlOutcome::Ok(()) | WlOutcome::Empty => return Ok(()),
                WlOutcome::Err(error) => return Err(error),
                WlOutcome::Unsupported => {}
            }
        }
        self.run_x11_with_fallback(
            &mut env,
            process_display.as_deref(),
            process_xauth.as_deref(),
            |ctx| {
                // Not `set_files`: it writes the path into the URI without encoding it.
                let contents = clipboard_file::formats(&path)?
                    .into_iter()
                    .map(|(target, contents)| ClipboardContent::Other(target.to_owned(), contents))
                    .collect();
                ctx.set(contents).map_err(|e| e.to_string())
            },
            |resolved| {
                let uri = url::Url::from_file_path(&path)
                    .map_err(|()| "failed to format clipboard file URL".to_owned())?;
                let payload = format!("{uri}\r\n");
                x11_subprocess_write_mime("text/uri-list", payload.as_bytes(), resolved)
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::{
            fs::{symlink, PermissionsExt},
            net::UnixListener,
        },
        sync::atomic::{AtomicUsize, Ordering},
    };

    /// Serializes script-creating tests in this module to avoid Linux `ETXTBSY`
    /// when another test thread calls `fork()` while a script FD is still open
    /// for writing.
    static SCRIPT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn write_executable_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn run_ignoring_etxtbsy<T>(mut f: impl FnMut() -> WlOutcome<T>) -> WlOutcome<T> {
        for _ in 0..8 {
            match f() {
                WlOutcome::Err(ref msg) if msg.contains("Text file busy") => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                other => return other,
            }
        }
        f()
    }

    #[test]
    fn construction_does_not_start_native_clipboard() {
        let backend = LinuxClipboard::new();
        assert!(backend.context.lock().unwrap().is_none());
    }

    #[test]
    fn rejects_relative_local_paths_before_clipboard_access() {
        let backend = LinuxClipboard::new();
        assert!(backend
            .write_file_url("relative.txt")
            .unwrap_err()
            .contains("absolute"));
        assert!(backend
            .write_image("relative.png")
            .unwrap_err()
            .contains("absolute"));
    }

    #[test]
    fn parses_xwayland_and_xorg_display_and_xauthority_from_cmdline() {
        let xwayland =
            b"/usr/bin/Xwayland\0:0\0-rootless\0-noreset\0-auth\0/run/user/1000/.mutter-Xwaylandauth.XYZ\0";
        assert_eq!(
            parse_xserver_cmdline(xwayland),
            (
                Some(":0".to_owned()),
                Some("/run/user/1000/.mutter-Xwaylandauth.XYZ".to_owned()),
            )
        );

        let xorg = b"/usr/lib/xorg/Xorg\0vt2\0-displayfd\x003\0-auth\0/var/run/xauth/A:1\0:1.0\0";
        assert_eq!(
            parse_xserver_cmdline(xorg),
            (
                Some(":1.0".to_owned()),
                Some("/var/run/xauth/A:1".to_owned()),
            )
        );

        assert_eq!(
            x11_socket_path(":0"),
            Some(PathBuf::from("/tmp/.X11-unix/X0"))
        );
        assert_eq!(
            x11_socket_path(":12.0"),
            Some(PathBuf::from("/tmp/.X11-unix/X12"))
        );
        assert_eq!(x11_socket_path("invalid"), None);
    }

    #[test]
    fn extracts_session_display_vars_from_proc_environ() {
        let raw = b"PATH=/usr/bin\0XDG_RUNTIME_DIR=/run/user/1000\0WAYLAND_DISPLAY=wayland-0\0DISPLAY=:0\0XAUTHORITY=/run/user/1000/.mutter-Xwaylandauth.1\0";
        let env = extract_env_vars(raw);
        assert_eq!(env.xdg_runtime_dir.as_deref(), Some("/run/user/1000"));
        assert_eq!(env.wayland_display.as_deref(), Some("wayland-0"));
        assert_eq!(env.display.as_deref(), Some(":0"));
        assert_eq!(
            env.xauthority.as_deref(),
            Some("/run/user/1000/.mutter-Xwaylandauth.1")
        );
    }

    #[test]
    fn discovers_preferred_wayland_socket_in_runtime_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("wayland-0.lock"), b"lock").unwrap();
        assert_eq!(discover_wayland_socket_in_dir(dir.path()), None);

        let _sock2 = UnixListener::bind(dir.path().join("wayland-2")).unwrap();
        assert_eq!(
            discover_wayland_socket_in_dir(dir.path()).as_deref(),
            Some("wayland-2")
        );

        let _sock0 = UnixListener::bind(dir.path().join("wayland-0")).unwrap();
        assert_eq!(
            discover_wayland_socket_in_dir(dir.path()).as_deref(),
            Some("wayland-0")
        );
    }

    #[test]
    fn explicit_display_stays_on_x11_even_when_wayland_socket_exists() {
        let dir = tempfile::tempdir().unwrap();
        let uid = current_uid().unwrap();
        let run_user_root = dir.path().join("run_user");
        let runtime_dir = run_user_root.join(uid.to_string());
        std::fs::create_dir_all(&runtime_dir).unwrap();
        let _wayland0 = UnixListener::bind(runtime_dir.join("wayland-0")).unwrap();

        // Fake /proc with a session process advertising WAYLAND_DISPLAY=wayland-0.
        let proc_root = dir.path().join("proc");
        let pid_dir = proc_root.join("100");
        std::fs::create_dir_all(&pid_dir).unwrap();
        std::fs::write(pid_dir.join("comm"), "niri\n").unwrap();
        std::fs::write(
            pid_dir.join("environ"),
            format!(
                "XDG_RUNTIME_DIR={}\0WAYLAND_DISPLAY=wayland-0\0",
                runtime_dir.display()
            ),
        )
        .unwrap();

        let x11_dir = dir.path().join("x11");
        std::fs::create_dir_all(&x11_dir).unwrap();

        let initial = ClipboardEnv {
            xdg_runtime_dir: Some(runtime_dir.to_string_lossy().into_owned()),
            wayland_display: None,
            display: Some(":99".to_owned()),
            xauthority: None,
        };
        let resolved = discover_clipboard_env_in(
            initial,
            Some(uid),
            &proc_root,
            &run_user_root,
            &x11_dir,
            None,
        );
        assert_eq!(resolved.display.as_deref(), Some(":99"));
        assert_eq!(
            resolved.wayland_display, None,
            "explicit DISPLAY must not hijack to host Wayland socket"
        );
        assert!(resolved.wayland_socket_path().is_none());

        // Contrast: when BOTH DISPLAY and WAYLAND_DISPLAY are unset, wayland-0 IS discovered.
        let headless = discover_clipboard_env_in(
            ClipboardEnv::default(),
            Some(uid),
            &proc_root,
            &run_user_root,
            &x11_dir,
            None,
        );
        assert_eq!(headless.wayland_display.as_deref(), Some("wayland-0"));
    }

    #[test]
    fn selects_preferred_text_mime_and_deduplicates_formats() {
        let raw =
            "UTF8_STRING\nSTRING\ntext/plain;charset=utf-8\ntext/plain\ntext/plain;charset=utf-8\n";
        let formats = deduplicate_formats(raw);
        assert_eq!(
            formats,
            vec![
                "UTF8_STRING",
                "STRING",
                "text/plain;charset=utf-8",
                "text/plain"
            ]
        );
        assert_eq!(select_text_mime(&formats), Some("text/plain;charset=utf-8"));
        assert_eq!(select_text_mime(&["image/png".to_owned()]), None);
    }

    #[test]
    fn detached_wl_copy_returns_immediately_when_resident_daemon_forks() {
        let _guard = SCRIPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let captured = dir.path().join("captured.txt");
        let script = dir.path().join("fake-wl-copy.sh");
        write_executable_script(
            &script,
            &format!(
                "#!/bin/sh\ncat > \"{}\"\n# Simulate wl-copy resident selection owner keeping inherited FDs open\n(sleep 5) &\nexit 0\n",
                captured.display()
            ),
        );

        let start = Instant::now();
        let outcome = run_ignoring_etxtbsy(|| {
            wl_copy_with(
                script.to_str().unwrap(),
                "text/plain;charset=utf-8",
                "Hello 剪贴板".as_bytes(),
                &ClipboardEnv::default(),
                Duration::from_secs(1),
            )
        });
        assert_eq!(outcome, WlOutcome::Ok(()));
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "detached wl-copy waited on background child: {:?}",
            start.elapsed()
        );
        assert_eq!(std::fs::read_to_string(&captured).unwrap(), "Hello 剪贴板");
    }

    #[test]
    fn wl_copy_large_payload_against_stalling_child_times_out_without_deadlock() {
        let _guard = SCRIPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("stalled-wl-copy.sh");
        // Never reads stdin; would deadlock synchronous write_all on >64 KiB payload.
        write_executable_script(&script, "#!/bin/sh\nsleep 10\n");

        let large_payload = vec![b'A'; 256 * 1024];
        let start = Instant::now();
        let outcome = run_ignoring_etxtbsy(|| {
            wl_copy_with(
                script.to_str().unwrap(),
                "image/png",
                &large_payload,
                &ClipboardEnv::default(),
                Duration::from_millis(150),
            )
        });
        assert!(
            matches!(outcome, WlOutcome::Err(ref msg) if msg.contains("timed out")),
            "expected timeout error, got {outcome:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "large payload wl_copy_with stalled past timeout: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn wl_copy_nonzero_exit_propagates_real_stderr_and_classifies_unsupported() {
        let _guard = SCRIPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();

        let err_script = dir.path().join("fail-wl-copy.sh");
        write_executable_script(
            &err_script,
            "#!/bin/sh\necho 'failed to allocate shared memory' >&2\nexit 1\n",
        );

        let outcome = run_ignoring_etxtbsy(|| {
            wl_copy_with(
                err_script.to_str().unwrap(),
                "text/plain;charset=utf-8",
                b"hello",
                &ClipboardEnv::default(),
                Duration::from_secs(1),
            )
        });
        assert_eq!(
            outcome,
            WlOutcome::Err("failed to allocate shared memory".to_owned())
        );

        let unsup_script = dir.path().join("unsup-wl-copy.sh");
        write_executable_script(
            &unsup_script,
            "#!/bin/sh\necho \"Compositor doesn't seem to support wlr-data-control protocol\" >&2\nexit 1\n",
        );

        let unsup = run_ignoring_etxtbsy(|| {
            wl_copy_with(
                unsup_script.to_str().unwrap(),
                "text/plain;charset=utf-8",
                b"hello",
                &ClipboardEnv::default(),
                Duration::from_secs(1),
            )
        });
        assert_eq!(unsup, WlOutcome::Unsupported);
    }

    #[test]
    fn stalled_wl_paste_times_out_caps_output_and_classifies_empty_or_unsupported() {
        let _guard = SCRIPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            classify_wl_paste_failure("Nothing is copied\n"),
            WlOutcome::Empty
        );
        assert_eq!(
            classify_wl_paste_failure("No suitable type of content copied\n"),
            WlOutcome::Empty
        );
        assert_eq!(
            classify_wl_paste_failure("no SUITABLE type of content COPIED"),
            WlOutcome::Empty
        );
        assert_eq!(
            classify_wl_paste_failure("Compositor does not support wlr-data-control\n"),
            WlOutcome::Unsupported
        );

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("stalled-wl-paste.sh");
        write_executable_script(&script, "#!/bin/sh\nsleep 10\n");

        let start = Instant::now();
        let outcome = run_ignoring_etxtbsy(|| {
            wl_paste_with(
                script.to_str().unwrap(),
                &["--list-types"],
                &ClipboardEnv::default(),
                Duration::from_millis(120),
            )
        });
        assert!(matches!(outcome, WlOutcome::Err(msg) if msg.contains("timed out")));
        assert!(start.elapsed() < Duration::from_secs(1));

        // Verify stdout cap and non-hanging return when a descendant keeps FDs open.
        let leaky = dir.path().join("leaky-wl-paste.sh");
        write_executable_script(
            &leaky,
            "#!/bin/sh\nprintf '0123456789abcdef'\n(sleep 5) &\nexit 0\n",
        );

        let start = Instant::now();
        let capped = run_ignoring_etxtbsy(|| {
            wl_paste_with_cap(
                leaky.to_str().unwrap(),
                &[],
                &ClipboardEnv::default(),
                Duration::from_secs(1),
                8,
            )
        });
        assert_eq!(capped, WlOutcome::Ok(b"01234567".to_vec()));
        assert!(start.elapsed() < Duration::from_millis(800));
    }

    #[test]
    fn x11_subprocess_passes_discovered_display_and_xauthority_via_command_env() {
        let _guard = SCRIPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let env_out = dir.path().join("env.txt");
        let copy_script = dir.path().join("fake-xclip-copy.sh");
        write_executable_script(
            &copy_script,
            &format!(
                "#!/bin/sh\nprintf '%s|%s|' \"$DISPLAY\" \"$XAUTHORITY\" > \"{}\"\ncat >> \"{}\"\n",
                env_out.display(),
                env_out.display()
            ),
        );
        let paste_script = dir.path().join("fake-xclip-paste.sh");
        write_executable_script(
            &paste_script,
            "#!/bin/sh\nprintf '%s|%s' \"$DISPLAY\" \"$XAUTHORITY\"\n",
        );

        let env = ClipboardEnv {
            xdg_runtime_dir: Some("/run/user/1000".to_owned()),
            wayland_display: None,
            display: Some(":42".to_owned()),
            xauthority: Some("/run/user/1000/.mutter-Xwaylandauth.TEST".to_owned()),
        };

        let copy_res = run_ignoring_etxtbsy(|| {
            x11_copy_with(
                copy_script.to_str().unwrap(),
                &["-selection", "clipboard", "-i"],
                b"payload",
                &env,
                Duration::from_secs(1),
            )
        });
        assert_eq!(copy_res, WlOutcome::Ok(()));
        assert_eq!(
            std::fs::read_to_string(&env_out).unwrap(),
            ":42|/run/user/1000/.mutter-Xwaylandauth.TEST|payload"
        );

        let paste_res = run_ignoring_etxtbsy(|| {
            x11_paste_with(
                paste_script.to_str().unwrap(),
                &["-selection", "clipboard", "-o"],
                &env,
                Duration::from_secs(1),
            )
        });
        assert_eq!(
            paste_res,
            WlOutcome::Ok(b":42|/run/user/1000/.mutter-Xwaylandauth.TEST".to_vec())
        );
    }

    #[test]
    fn stalled_data_control_probe_closes_fd_and_negative_cache_expires() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("wayland-stalled");
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        // Accept on a background thread and keep peer silent so the probe hits its timeout.
        let accept_path = sock_path.clone();
        let (peer_tx, peer_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = peer_tx.send(stream);
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let start = Instant::now();
        let outcome = probe_wayland_data_control(&accept_path, Duration::from_millis(100));
        assert_eq!(outcome, ProbeOutcome::TransientFailure);
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "probe hung past timeout: {:?}",
            start.elapsed()
        );
        server.join().unwrap();

        // Confirm the probe closed its client socket FD (peer observes EOF).
        if let Ok(mut peer) = peer_rx.recv_timeout(Duration::from_millis(200)) {
            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut drain = Vec::new();
            let _ = peer.read_to_end(&mut drain);
            let mut probe_eof = [0u8; 1];
            assert_eq!(
                peer.read(&mut probe_eof).unwrap(),
                0,
                "client socket FD should be closed after probe timeout"
            );
        }

        // Verify negative cache expires and retries cleanly.
        let cache = Mutex::new(HashMap::new());
        let attempts = AtomicUsize::new(0);
        let first = wayland_supports_data_control_cached(
            &cache,
            &sock_path,
            Duration::from_secs(10),
            Duration::from_millis(40),
            Duration::from_millis(40),
            |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                ProbeOutcome::TransientFailure
            },
        );
        assert!(!first);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Within TTL: served from cache without re-probing.
        let cached = wayland_supports_data_control_cached(
            &cache,
            &sock_path,
            Duration::from_secs(10),
            Duration::from_millis(40),
            Duration::from_millis(40),
            |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                ProbeOutcome::Supported
            },
        );
        assert!(!cached);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // After TTL expires: retries and picks up recovery.
        std::thread::sleep(Duration::from_millis(60));
        let recovered = wayland_supports_data_control_cached(
            &cache,
            &sock_path,
            Duration::from_secs(10),
            Duration::from_millis(40),
            Duration::from_millis(40),
            |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                ProbeOutcome::Supported
            },
        );
        assert!(recovered);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rejects_symlink_foreign_and_unreadable_xauthority_files() {
        let dir = tempfile::tempdir().unwrap();
        let uid = current_uid().unwrap();

        let valid = dir.path().join(".mutter-Xwaylandauth.VALID");
        std::fs::write(&valid, b"cookie").unwrap();
        assert!(is_valid_xauthority_file(&valid, Some(uid)));

        // Foreign UID must be rejected.
        let foreign_uid = uid.wrapping_add(1);
        assert!(!is_valid_xauthority_file(&valid, Some(foreign_uid)));

        // Symlink must be rejected even if target is readable and owned by uid.
        let link_dir = tempfile::tempdir().unwrap();
        let link = link_dir.path().join(".mutter-Xwaylandauth.SYMLINK");
        symlink(&valid, &link).unwrap();
        assert!(!is_valid_xauthority_file(&link, Some(uid)));
        assert_eq!(
            discover_runtime_xauthority(link_dir.path(), Some(uid)),
            None
        );

        // Unreadable file must be rejected (skipped if running as root, which bypasses mode 0000).
        if uid != 0 {
            let unreadable_dir = tempfile::tempdir().unwrap();
            let unreadable = unreadable_dir.path().join(".mutter-Xwaylandauth.LOCKED");
            std::fs::write(&unreadable, b"secret").unwrap();
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
            assert!(!is_valid_xauthority_file(&unreadable, Some(uid)));
            assert_eq!(
                discover_runtime_xauthority(unreadable_dir.path(), Some(uid)),
                None
            );
            // Restore perms so tempdir cleanup always succeeds.
            let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600));
        }

        // Valid runtime xauthority is still discovered when present.
        assert_eq!(
            discover_runtime_xauthority(dir.path(), Some(uid)).as_deref(),
            valid.to_str()
        );
    }

    #[test]
    fn proc_discovery_sorts_pids_validates_sockets_and_skips_bad_auth() {
        let dir = tempfile::tempdir().unwrap();
        let uid = current_uid().unwrap();
        let proc_root = dir.path().join("proc");
        let x11_dir = dir.path().join("x11");
        let run_user_root = dir.path().join("run_user");
        std::fs::create_dir_all(&x11_dir).unwrap();
        std::fs::create_dir_all(&run_user_root).unwrap();

        // Regular file at X0 is NOT a Unix socket and must be rejected.
        std::fs::write(x11_dir.join("X0"), b"not a socket").unwrap();
        // Real Unix socket at X1 must be accepted.
        let _x1 = UnixListener::bind(x11_dir.join("X1")).unwrap();

        let good_auth = dir.path().join("good.auth");
        std::fs::write(&good_auth, b"cookie").unwrap();
        let bad_link = dir.path().join("link.auth");
        symlink(&good_auth, &bad_link).unwrap();

        // PID 50 has symlink -auth and fake regular-file :0 -> both rejected.
        let pid50 = proc_root.join("50");
        std::fs::create_dir_all(&pid50).unwrap();
        std::fs::write(pid50.join("comm"), "Xorg\n").unwrap();
        std::fs::write(
            pid50.join("cmdline"),
            format!("/usr/lib/xorg/Xorg\0:0\0-auth\0{}\0", bad_link.display()),
        )
        .unwrap();

        // PID 100 has valid :1 socket and valid readable -auth -> accepted.
        let pid100 = proc_root.join("100");
        std::fs::create_dir_all(&pid100).unwrap();
        std::fs::write(pid100.join("comm"), "Xorg\n").unwrap();
        std::fs::write(
            pid100.join("cmdline"),
            format!("/usr/lib/xorg/Xorg\0:1\0-auth\0{}\0", good_auth.display()),
        )
        .unwrap();

        let resolved = discover_clipboard_env_in(
            ClipboardEnv::default(),
            Some(uid),
            &proc_root,
            &run_user_root,
            &x11_dir,
            None,
        );
        assert_eq!(resolved.display.as_deref(), Some(":1"));
        assert_eq!(resolved.xauthority.as_deref(), good_auth.to_str());

        // Foreign UID must not inspect Xorg -auth either.
        let foreign = discover_clipboard_env_in(
            ClipboardEnv::default(),
            Some(uid.wrapping_add(1)),
            &proc_root,
            &run_user_root,
            &x11_dir,
            None,
        );
        assert_eq!(foreign.display, None);
        assert_eq!(foreign.xauthority, None);
    }

    #[test]
    fn no_env_set_var_in_production_clipboard_code() {
        let source = include_str!("clipboard.rs");
        let prod_section = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("clipboard.rs should contain #[cfg(test)] mod tests");
        assert!(
            prod_section.len() > 10_000,
            "unexpectedly short production section"
        );
        assert!(
            !prod_section.contains("set_var("),
            "production clipboard code must not call std::env::set_var"
        );
    }

    /// Needs an active X11 or Wayland desktop session; CI runs it under `xvfb-run`.
    #[test]
    #[ignore = "requires an X11 or Wayland display"]
    fn native_clipboard_round_trips_text_on_x11() {
        let backend = LinuxClipboard::new();
        backend
            .write_text("cua-driver clipboard test 中文".into())
            .unwrap();
        assert_eq!(
            backend.read_text().unwrap().as_deref(),
            Some("cua-driver clipboard test 中文")
        );
        assert!(!backend.available_formats().unwrap().is_empty());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().canonicalize().unwrap().join("Invoice #42.txt");
        std::fs::write(&file, "x").unwrap();
        let file = file.to_str().unwrap();
        backend.write_file_url(file).unwrap();
        let uri = url::Url::from_file_path(file).unwrap().to_string();
        assert!(uri.ends_with("/Invoice%20%2342.txt"), "{uri}");
        assert_eq!(
            backend
                .with_x11_context(|ctx| ctx.get_files().map_err(|e| e.to_string()))
                .unwrap(),
            [uri]
        );
        assert_eq!(backend.read_text().unwrap().as_deref(), Some(file));
    }
}
