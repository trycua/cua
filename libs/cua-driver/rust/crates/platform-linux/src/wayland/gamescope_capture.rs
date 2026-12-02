// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The composited gamescope frame, through gamescope's own
//! `gamescope_control` global (version 3 and later). gamescope's Wayland
//! socket offers no wlr-screencopy or ext-image-copy-capture, Gaming Mode
//! runs no xdg-desktop-portal, and its rootless Xwayland holds X11 clients
//! only. `take_screenshot` asks gamescope to write its full composition,
//! native Wayland surfaces included, to a file; `screenshot_taken` says it is
//! written. gamescope tells no client about a failed screenshot, so the wait
//! has a deadline.
//!
//! gamescope sets `GAMESCOPE_WAYLAND_DISPLAY` for the processes it starts.
//! Only that variable selects this route, so a gamescope running nested in
//! another desktop never stands in for that desktop's capture.

use std::ffi::OsString;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};

use self::protocol::gamescope_control::{
    Event as ControlEvent, GamescopeControl, ScreenshotFlags, ScreenshotType,
};

mod protocol {
    use wayland_client;

    pub mod __interfaces {
        wayland_scanner::generate_interfaces!("./protocols/gamescope-control.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("./protocols/gamescope-control.xml");
}

/// The variable gamescope sets for its children.
pub(crate) const SOCKET_ENV: &str = "GAMESCOPE_WAYLAND_DISPLAY";

/// The `gamescope_control` version that added `take_screenshot` and
/// `screenshot_taken`.
const SCREENSHOT_SINCE: u32 = 3;

/// How long gamescope has to repaint, read back and encode the frame. It
/// writes the PNG on its own thread after the next repaint; a 4K frame takes
/// it a noticeable part of a second.
const SCREENSHOT_DEADLINE: Duration = Duration::from_secs(5);

/// gamescope keeps one pending screenshot: a second request before the first
/// is painted replaces it. One capture at a time from this process.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The gamescope socket this process was started under, or `None` when it
/// was not started by gamescope.
pub(crate) fn session_socket() -> Option<PathBuf> {
    socket_path(
        std::env::var_os(SOCKET_ENV),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )
}

/// The socket a `GAMESCOPE_WAYLAND_DISPLAY` of `name` names, the way
/// libwayland resolves a display name: an absolute name is the path, any
/// other is relative to an absolute `XDG_RUNTIME_DIR`.
fn socket_path(name: Option<OsString>, runtime_dir: Option<OsString>) -> Option<PathBuf> {
    let name = PathBuf::from(name.filter(|name| !name.is_empty())?);
    if name.is_absolute() {
        return Some(name);
    }
    let runtime_dir = PathBuf::from(runtime_dir?);
    runtime_dir.is_absolute().then(|| runtime_dir.join(name))
}

/// gamescope's full composition, as PNG bytes, from the gamescope at
/// `socket`. Fails when that gamescope offers no `gamescope_control` of
/// version 3 or later, or writes no screenshot within `deadline`.
/// `deadline` covers the wait for an earlier capture from this process too.
pub(crate) fn capture_display(socket: &Path, deadline: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + deadline;
    let _one = loop {
        match ONE_AT_A_TIME.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                bail!("an earlier gamescope capture is still running")
            }
        }
    };
    if Instant::now() >= deadline {
        bail!("an earlier gamescope capture is still running");
    }
    let stream = connect_by(socket, deadline)
        .with_context(|| format!("gamescope socket {} unreachable", socket.display()))?;
    let connection =
        Connection::from_socket(stream).context("gamescope Wayland connection failed")?;
    let mut queue = connection.new_event_queue();
    connection.display().get_registry(&queue.handle(), ());
    let mut state = State::default();
    let sync = Synced::default();
    connection.display().sync(&queue.handle(), sync.clone());
    dispatch_until(&mut queue, &mut state, deadline, |_| sync.done())
        .context("gamescope did not list its globals in time")?;
    let Some(control) = state.control.clone() else {
        bail!("gamescope offers no gamescope_control of version {SCREENSHOT_SINCE} or later");
    };

    let scratch = ScratchDir::create()?;
    let path = scratch.0.join("screenshot.png");
    let path_text = path
        .to_str()
        .context("screenshot path is not UTF-8")?
        .to_owned();
    control.take_screenshot(
        path_text.clone(),
        ScreenshotType::FullComposition,
        ScreenshotFlags::empty(),
    );
    dispatch_until(&mut queue, &mut state, deadline, |state| {
        state.taken.contains(&path_text)
    })
    .context("gamescope wrote no screenshot in time")?;
    control.destroy();
    let _ = connection.flush();

    let png = std::fs::read(&path)
        .with_context(|| format!("reading gamescope's screenshot {}", path.display()))?;
    cua_driver_core::image_utils::png_dimensions(&png)
        .context("gamescope's screenshot is not a PNG")?;
    Ok(png)
}

/// gamescope's composited frame. Any failure passes on to the next route.
/// On an X11 desktop the frame must have the X11 root's size, which pointer
/// input uses; gamescope scales a smaller Xwayland up to its output, so a
/// frame of another size passes on too.
pub(crate) fn display_route(
    socket: &Path,
    desktop: crate::desktop::Desktop,
    x11_root_size: impl FnOnce() -> anyhow::Result<(u32, u32)>,
) -> crate::routes::Outcome<Vec<u8>> {
    let png = match capture_display(socket, SCREENSHOT_DEADLINE) {
        Ok(png) => png,
        Err(e) => {
            tracing::warn!("gamescope capture unavailable ({e:#}); trying the next route");
            return crate::routes::Outcome::NotApplicable;
        }
    };
    if matches!(
        desktop,
        crate::desktop::Desktop::X11 | crate::desktop::Desktop::XWayland(_)
    ) {
        let frame = cua_driver_core::image_utils::png_dimensions(&png).ok();
        let root = x11_root_size().ok();
        if frame.is_none() || frame != root {
            tracing::warn!(
                "gamescope frame {frame:?} differs from the X11 root {root:?}; trying the next route"
            );
            return crate::routes::Outcome::NotApplicable;
        }
    }
    crate::routes::Outcome::Done(png)
}

#[derive(Default)]
struct State {
    control: Option<GamescopeControl>,
    /// Paths of every `screenshot_taken`: gamescope sends each one to all of
    /// its control clients.
    taken: Vec<String>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == GamescopeControl::interface().name && version >= SCREENSHOT_SINCE {
                state.control = Some(registry.bind(name, SCREENSHOT_SINCE, qh, ()));
            }
        }
    }
}

impl Dispatch<GamescopeControl, ()> for State {
    fn event(
        state: &mut Self,
        _: &GamescopeControl,
        event: ControlEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ControlEvent::ScreenshotTaken { path } = event {
            state.taken.push(path);
        }
    }
}

/// Set when a `wl_display.sync` is answered.
#[derive(Clone, Default)]
struct Synced(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Synced {
    fn done(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl Dispatch<wayland_client::protocol::wl_callback::WlCallback, Synced> for State {
    fn event(
        _: &mut Self,
        _: &wayland_client::protocol::wl_callback::WlCallback,
        _: wayland_client::protocol::wl_callback::Event,
        synced: &Synced,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        synced.0.store(true, Ordering::SeqCst);
    }
}

/// Connect to `socket` without blocking past `deadline`: a blocking
/// connect waits as long as the listener's backlog stays full.
fn connect_by(socket: &Path, deadline: Instant) -> Result<std::os::unix::net::UnixStream> {
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = socket.as_os_str().as_bytes();
    // SAFETY: an all-zero sockaddr_un is a valid value.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        bail!("socket path is too long or holds a NUL");
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in address.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    // SAFETY: plain socket(2); the result is checked before it is owned.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("socket");
    }
    // SAFETY: `fd` is a new socket this function owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    loop {
        // Every attempt, the first and each retry, starts before the deadline.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("gamescope accepted no connection in time");
        }
        // SAFETY: `address` is a filled sockaddr_un of the size passed.
        let connected = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                std::ptr::addr_of!(address).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if connected == 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            // A full backlog: Linux answers a non-blocking AF_UNIX connect
            // with EAGAIN and nothing to poll for, so try again shortly.
            Some(libc::EAGAIN) => {
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            _ => return Err(error).context("connect"),
        }
    }
    let stream = std::os::unix::net::UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Dispatch gamescope's events until `done` holds or `deadline` passes.
fn dispatch_until(
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    done: impl Fn(&State) -> bool,
) -> Result<()> {
    loop {
        queue
            .dispatch_pending(state)
            .context("gamescope Wayland dispatch failed")?;
        if done(state) {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out");
        }
        queue.flush().context("gamescope Wayland flush failed")?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut pfd = libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: one valid pollfd that outlives the call.
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("poll on gamescope's Wayland socket failed");
        }
        if ready == 0 {
            continue;
        }
        match guard.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(error))
                if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error).context("gamescope Wayland read failed"),
        }
    }
}

/// A directory only this user can enter, for gamescope to write the
/// screenshot into, removed with what it holds when dropped.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn create() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!(
            "cua-driver-gamescope-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn the_socket_resolves_like_a_wayland_display_name() {
        let some = |text: &str| Some(OsString::from(text));
        assert_eq!(
            socket_path(some("gamescope-0"), some("/run/user/1000")),
            Some(PathBuf::from("/run/user/1000/gamescope-0"))
        );
        assert_eq!(
            socket_path(some("/tmp/gs/gamescope-1"), None),
            Some(PathBuf::from("/tmp/gs/gamescope-1"))
        );
        assert_eq!(socket_path(None, some("/run/user/1000")), None);
        assert_eq!(socket_path(some(""), some("/run/user/1000")), None);
        assert_eq!(socket_path(some("gamescope-0"), None), None);
        assert_eq!(socket_path(some("gamescope-0"), some("relative")), None);
    }

    /// What the fake gamescope does with a `take_screenshot`.
    #[derive(Clone, Copy)]
    enum Answer {
        /// Write `PNG` to the path and send `screenshot_taken`.
        Write,
        /// Stay silent, as gamescope does when a screenshot fails.
        Silent,
    }

    /// A 2x1 PNG: one red pixel, one blue.
    fn png() -> Vec<u8> {
        cua_driver_core::image_utils::encode_rgba_to_png(&[255, 0, 0, 255, 0, 0, 255, 255], 2, 1)
            .unwrap()
    }

    /// A minimal gamescope on the Wayland wire: one `gamescope_control` of
    /// `version` as global 1, answering syncs and `take_screenshot`.
    fn fake_gamescope(
        listener: UnixListener,
        version: Option<u32>,
        answer: Answer,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut registry = None;
            let mut control = None;
            while let Some((object, opcode, args)) = read_message(&mut client) {
                match (object, opcode) {
                    // wl_display.sync(callback)
                    (1, 0) => {
                        let callback = u32_at(&args, 0);
                        send(&mut client, callback, 0, &[0u32.to_ne_bytes().to_vec()]);
                        send(&mut client, 1, 1, &[callback.to_ne_bytes().to_vec()]);
                    }
                    // wl_display.get_registry(registry)
                    (1, 1) => {
                        let id = u32_at(&args, 0);
                        registry = Some(id);
                        if let Some(version) = version {
                            send(
                                &mut client,
                                id,
                                0,
                                &[
                                    1u32.to_ne_bytes().to_vec(),
                                    string("gamescope_control"),
                                    version.to_ne_bytes().to_vec(),
                                ],
                            );
                        }
                    }
                    // wl_registry.bind(name, interface, version, id)
                    (id, 0) if Some(id) == registry => {
                        let (_, rest) = take_string(&args[4..]);
                        assert_eq!(u32_at(rest, 0), SCREENSHOT_SINCE);
                        control = Some(u32_at(rest, 4));
                    }
                    // gamescope_control.take_screenshot(path, type, flags)
                    (id, 2) if Some(id) == control => {
                        let (path, rest) = take_string(&args);
                        assert_eq!(u32_at(rest, 0), u32::from(ScreenshotType::FullComposition));
                        if let Answer::Write = answer {
                            std::fs::write(&path, png()).unwrap();
                            send(&mut client, id, 2, &[string(&path)]);
                        }
                    }
                    _ => {}
                }
            }
        })
    }

    fn read_message(client: &mut UnixStream) -> Option<(u32, u16, Vec<u8>)> {
        let mut header = [0u8; 8];
        client.read_exact(&mut header).ok()?;
        let object = u32_at(&header, 0);
        let word = u32_at(&header, 4);
        let mut args = vec![0u8; (word >> 16) as usize - 8];
        client.read_exact(&mut args).ok()?;
        Some((object, word as u16, args))
    }

    fn send(client: &mut UnixStream, object: u32, opcode: u16, args: &[Vec<u8>]) {
        let body: Vec<u8> = args.concat();
        let size = (8 + body.len()) as u32;
        let mut message = object.to_ne_bytes().to_vec();
        message.extend((size << 16 | u32::from(opcode)).to_ne_bytes());
        message.extend(body);
        let _ = client.write_all(&message);
    }

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    fn string(text: &str) -> Vec<u8> {
        let len = text.len() as u32 + 1;
        let mut out = len.to_ne_bytes().to_vec();
        out.extend(text.as_bytes());
        out.push(0);
        out.resize(4 + (len as usize).div_ceil(4) * 4, 0);
        out
    }

    fn take_string(bytes: &[u8]) -> (String, &[u8]) {
        let len = u32_at(bytes, 0) as usize;
        let text = String::from_utf8(bytes[4..4 + len - 1].to_vec()).unwrap();
        (text, &bytes[4 + len.div_ceil(4) * 4..])
    }

    /// Tests that capture run one at a time, so one test holding
    /// [`ONE_AT_A_TIME`] never eats another's deadline.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn fake_socket(version: Option<u32>, answer: Answer) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("gamescope-0");
        let listener = UnixListener::bind(&socket).unwrap();
        fake_gamescope(listener, version, answer);
        (dir, socket)
    }

    #[test]
    fn the_capture_is_the_frame_gamescope_wrote() {
        let _serial = serial();
        let (_dir, socket) = fake_socket(Some(7), Answer::Write);
        let captured = capture_display(&socket, Duration::from_secs(5)).unwrap();
        assert_eq!(captured, png());
    }

    #[test]
    fn a_gamescope_without_take_screenshot_is_refused() {
        let _serial = serial();
        for version in [None, Some(2)] {
            let (_dir, socket) = fake_socket(version, Answer::Write);
            let error = capture_display(&socket, Duration::from_secs(5)).unwrap_err();
            assert_eq!(
                error.to_string(),
                "gamescope offers no gamescope_control of version 3 or later",
                "{version:?}"
            );
        }
    }

    #[test]
    fn on_x11_only_a_frame_of_the_root_size_is_the_desktop() {
        let _serial = serial();
        use crate::desktop::{Compositor, Desktop};
        use crate::routes::Outcome;
        let route = |desktop, root: anyhow::Result<(u32, u32)>| {
            let (_dir, socket) = fake_socket(Some(3), Answer::Write);
            display_route(&socket, desktop, || root)
        };
        for desktop in [Desktop::X11, Desktop::XWayland(Compositor::Other)] {
            assert!(
                matches!(route(desktop, Ok((2, 1))), Outcome::Done(frame) if frame == png()),
                "{desktop:?}"
            );
            assert!(
                matches!(route(desktop, Ok((4, 2))), Outcome::NotApplicable),
                "{desktop:?}"
            );
            assert!(
                matches!(
                    route(desktop, Err(anyhow::anyhow!("no X"))),
                    Outcome::NotApplicable
                ),
                "{desktop:?}"
            );
        }
        let wayland = route(Desktop::Wayland(Compositor::Other), Ok((4, 2)));
        assert!(matches!(wayland, Outcome::Done(frame) if frame == png()));
    }

    #[test]
    fn an_unreachable_gamescope_passes_on() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let outcome = display_route(
            &dir.path().join("gamescope-0"),
            crate::desktop::Desktop::X11,
            || Ok((2, 1)),
        );
        assert!(matches!(outcome, crate::routes::Outcome::NotApplicable));
    }

    #[test]
    fn a_capture_waiting_on_an_earlier_one_keeps_its_deadline() {
        let _serial = serial();
        let (_dir, socket) = fake_socket(Some(3), Answer::Write);
        let (held, release) = (
            std::sync::mpsc::channel::<()>(),
            std::sync::mpsc::channel::<()>(),
        );
        let (held_tx, held_rx) = held;
        let (release_tx, release_rx) = release;
        let earlier = std::thread::spawn(move || {
            let _earlier = ONE_AT_A_TIME
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        held_rx.recv().unwrap();
        let started = Instant::now();
        let outcome = capture_display(&socket, Duration::from_millis(200));
        let elapsed = started.elapsed();
        release_tx.send(()).unwrap();
        earlier.join().unwrap();
        assert_eq!(
            outcome.unwrap_err().to_string(),
            "an earlier gamescope capture is still running"
        );
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }

    /// A listener that admits one pending connection (`listen(fd, 0)`).
    fn backlog_of_one() -> (tempfile::TempDir, PathBuf, UnixListener) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("gamescope-0");
        let listener = UnixListener::bind(&socket).unwrap();
        // SAFETY: listen(2) on the bound listener's own descriptor.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        listener.set_nonblocking(true).unwrap();
        (dir, socket, listener)
    }

    /// `connect_by(socket, deadline)` on another thread, failing the test
    /// instead of hanging it if the connect blocks.
    fn connect_bounded(socket: &Path, deadline: Instant) -> Result<std::os::unix::net::UnixStream> {
        let socket = socket.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(connect_by(&socket, deadline));
        });
        rx.recv_timeout(Duration::from_secs(3))
            .expect("connect_by blocked past its deadline")
    }

    #[test]
    fn a_full_backlog_fails_by_the_deadline() {
        let (_dir, socket, _listener) = backlog_of_one();
        // Fill the backlog with connections nobody accepts. A slot is taken
        // on the first attempt, so the generous deadline only bounds the
        // last, refused attempt.
        let mut pending = Vec::new();
        let full = loop {
            match connect_bounded(&socket, Instant::now() + Duration::from_secs(1)) {
                Ok(stream) => pending.push(stream),
                Err(error) => break error,
            }
            assert!(pending.len() < 1024, "the backlog never filled");
        };
        assert_eq!(full.to_string(), "gamescope accepted no connection in time");
        assert!(!pending.is_empty());
        let started = Instant::now();
        let error = connect_bounded(&socket, started + Duration::from_millis(200)).unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(
            error.to_string(),
            "gamescope accepted no connection in time"
        );
        assert!(
            elapsed >= Duration::from_millis(200) && elapsed < Duration::from_secs(1),
            "{elapsed:?}"
        );
    }

    #[test]
    fn no_connection_is_made_once_the_deadline_has_passed() {
        let (_dir, socket, listener) = backlog_of_one();
        let error = connect_bounded(&socket, Instant::now()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "gamescope accepted no connection in time"
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn a_screenshot_gamescope_never_reports_times_out() {
        let _serial = serial();
        let (_dir, socket) = fake_socket(Some(3), Answer::Silent);
        let started = Instant::now();
        let error = capture_display(&socket, Duration::from_millis(300)).unwrap_err();
        assert_eq!(error.to_string(), "gamescope wrote no screenshot in time");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
