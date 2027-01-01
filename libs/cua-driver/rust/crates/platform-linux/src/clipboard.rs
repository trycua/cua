// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use clipboard_rs::{
    common::RustImage, Clipboard, ClipboardContent, ClipboardContext, ContentFormat,
};
use cua_driver_core::clipboard::ClipboardBackend;

use crate::clipboard_file;

const WAYLAND_INIT_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Default)]
enum ContextState {
    #[default]
    Empty,
    Initializing(Instant),
    Ready(ClipboardContext),
}

#[derive(Default)]
struct InitState {
    context: ContextState,
    generation: u64,
    last_error: Option<(u64, String)>,
}

#[derive(Default)]
pub struct LinuxClipboard {
    shared: Arc<(Mutex<InitState>, Condvar)>,
}

impl LinuxClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_context<T>(
        &self,
        op: impl FnOnce(&ClipboardContext) -> clipboard_rs::Result<T>,
    ) -> Result<T, String> {
        use ContextState::*;
        let (lock, done) = &*self.shared;
        let mut state = lock.lock().map_err(|_| "clipboard lock was poisoned")?;
        if matches!(state.context, Empty) {
            if std::env::var_os("WAYLAND_DISPLAY").is_none()
                && std::env::var_os("WAYLAND_SOCKET").is_none()
            {
                state.context = Ready(ClipboardContext::new().map_err(|e| e.to_string())?);
            } else {
                let shared = Arc::clone(&self.shared);
                let deadline = Instant::now() + WAYLAND_INIT_TIMEOUT;
                std::thread::Builder::new()
                    .spawn(move || {
                        let result = ClipboardContext::new().map(Ready);
                        let mut state = shared.0.lock().unwrap();
                        state.context = result.unwrap_or_else(|e| {
                            state.last_error = Some((state.generation, e.to_string()));
                            Empty
                        });
                        shared.1.notify_all();
                    })
                    .map_err(|e| e.to_string())?;
                state.generation += 1;
                state.context = Initializing(deadline);
            }
        }
        if let Initializing(deadline) = state.context {
            // Every waiter shares one deadline. Keep a late result, including X11's owner thread.
            let generation = state.generation;
            if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                (state, _) = done
                    .wait_timeout_while(state, remaining, |s| {
                        s.generation == generation && matches!(s.context, Initializing(_))
                    })
                    .map_err(|_| "clipboard lock was poisoned")?;
            }
            if let Some((_, error)) = state.last_error.as_ref().filter(|e| e.0 == generation) {
                return Err(error.clone());
            }
            if state.generation != generation || matches!(state.context, Empty) {
                return Err("clipboard initialization failed".into());
            }
        }
        let Ready(ctx) = &state.context else {
            return Err("Wayland clipboard initialization timed out".into());
        };
        let result = op(ctx);
        if result.is_err() && matches!(ctx, ClipboardContext::Wayland(_)) {
            state.context = Empty;
        }
        result.map_err(|e| e.to_string())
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

impl ClipboardBackend for LinuxClipboard {
    fn available_formats(&self) -> Result<Vec<String>, String> {
        self.with_context(Clipboard::available_formats)
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        self.with_context(|ctx| {
            let has_text = ctx.has(ContentFormat::Text);
            has_text.then(|| ctx.get_text()).transpose()
        })
    }

    fn write_text(&self, text: String) -> Result<(), String> {
        self.with_context(|ctx| ctx.set_text(text))
    }

    fn write_image(&self, absolute_path: &str) -> Result<(), String> {
        let path = absolute_existing_file(absolute_path)?;
        let image = clipboard_rs::RustImageData::from_path(&path.to_string_lossy())
            .map_err(|e| e.to_string())?;
        self.with_context(|ctx| ctx.set_image(image))
    }

    fn write_file_url(&self, absolute_path: &str) -> Result<(), String> {
        // Not `set_files`: it writes the path into the URI without encoding it.
        let contents = clipboard_file::formats(&absolute_existing_file(absolute_path)?)?
            .into_iter()
            .map(|(target, contents)| ClipboardContent::Other(target.to_owned(), contents))
            .collect();
        self.with_context(|ctx| ctx.set(contents))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::{assert_passes, child, Xvfb};
    use crate::wayland::fake_pointer::{global_event, message, word};
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    fn assert_empty(backend: &LinuxClipboard) {
        assert!(matches!(
            backend.shared.0.lock().unwrap().context,
            ContextState::Empty
        ));
    }

    #[test]
    fn construction_does_not_start_native_clipboard() {
        let backend = LinuxClipboard::new();
        assert_empty(&backend);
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
        assert_empty(&backend);
    }

    fn wayland_listener(path: impl AsRef<Path>) -> UnixListener {
        let listener = UnixListener::bind(path).unwrap();
        socket2::SockRef::from(&listener)
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        listener
    }

    fn answer_registry(mut stream: UnixStream, data_control: bool) {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut requests = [0; 24];
        stream.read_exact(&mut requests).unwrap();
        assert_eq!(
            word(&requests, 1),
            (12 << 16) | 1,
            "wl_display.get_registry"
        );
        assert_eq!(word(&requests, 4), 12 << 16, "wl_display.sync");
        if data_control {
            let global = global_event(word(&requests, 2), 1, "zwlr_data_control_manager_v1", 1);
            stream.write_all(&global).unwrap();
        }
        stream
            .write_all(&message(word(&requests, 5), 0, &[0; 4]))
            .unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    }

    fn assert_stalled(backend: &Arc<LinuxClipboard>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let start = Instant::now();
        for _ in 0..2 {
            let backend = Arc::clone(backend);
            let tx = tx.clone();
            std::thread::spawn(move || {
                let write = backend.write_text("never sent".into());
                let retry = Instant::now();
                let read = backend.read_text();
                tx.send((write, retry - start, read, retry.elapsed()))
                    .unwrap();
            });
        }
        let timeout = "Wayland clipboard initialization timed out";
        for _ in 0..2 {
            let (write, elapsed, read, retry) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(write.unwrap_err(), timeout);
            assert_eq!(read.unwrap_err(), timeout);
            assert!(
                (WAYLAND_INIT_TIMEOUT..Duration::from_millis(800)).contains(&elapsed),
                "{elapsed:?}"
            );
            assert!(retry < Duration::from_millis(50), "{retry:?}");
        }
    }

    fn wait_for_init(backend: &LinuxClipboard) {
        let (lock, done) = &*backend.shared;
        let (state, timeout) = done
            .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(2), |s| {
                matches!(s.context, ContextState::Initializing(_))
            })
            .unwrap();
        assert!(!timeout.timed_out());
        assert_eq!(state.generation, 1);
    }

    fn assert_no_more_connections(listener: &UnixListener) {
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn stalled_wayland_init_shares_one_deadline_and_recovers() {
        use std::os::fd::IntoRawFd;
        if std::env::var_os("CUA_TEST_CHILD").is_none() {
            let test = "clipboard::tests::stalled_wayland_init_shares_one_deadline_and_recovers";
            for name in [
                "wayland-0",
                "nested/wayland-0",
                "./nested/wayland-0",
                "absolute",
                "inherited",
                "backlog",
            ] {
                let dir = tempfile::tempdir().unwrap();
                std::fs::create_dir(dir.path().join("nested")).unwrap();
                let mut run = child(test, dir.path());
                if name == "absolute" {
                    run.env("WAYLAND_DISPLAY", dir.path().join(name))
                        .env_remove("XDG_RUNTIME_DIR");
                } else {
                    run.env("WAYLAND_DISPLAY", name);
                }
                assert_passes(
                    run.env("XDG_SESSION_TYPE", "x11")
                        .env("DISPLAY", ":9999999"),
                );
            }
            return;
        }
        let name = std::env::var("WAYLAND_DISPLAY").unwrap();
        let path = PathBuf::from(std::env::var_os("HOME").unwrap()).join(&name);
        let listener = wayland_listener(&path);
        let inherited = (name == "inherited").then(|| {
            let (client, server) = UnixStream::pair().unwrap();
            std::env::set_var("WAYLAND_SOCKET", client.into_raw_fd().to_string());
            server
        });
        let queued = (name == "backlog").then(|| {
            socket2::SockRef::from(&listener).listen(0).unwrap();
            UnixStream::connect(&path).unwrap()
        });
        let backend = Arc::new(LinuxClipboard::new());
        assert_stalled(&backend);
        if queued.is_some() {
            drop(listener.accept().unwrap());
        }
        let stream = inherited.unwrap_or_else(|| listener.accept().unwrap().0);
        answer_registry(stream, true);
        wait_for_init(&backend);
        for _ in 0..3 {
            assert!(backend
                .with_context(|ctx| Ok(matches!(ctx, ClipboardContext::Wayland(_))))
                .unwrap());
        }
        assert_eq!(
            backend
                .with_context::<()>(|_| Err("operation failed".into()))
                .unwrap_err(),
            "operation failed"
        );
        assert_empty(&backend);
        assert_no_more_connections(&listener);
        drop(listener);
        let error = backend.with_context(|_| Ok(())).unwrap_err();
        assert_empty(&backend);
        assert_eq!(
            backend.shared.0.lock().unwrap().last_error,
            Some((2, error))
        );
    }

    #[test]
    #[ignore = "requires Xvfb"]
    fn native_clipboard_round_trips_text_on_x11_after_wayland_stall() {
        let test = "clipboard::tests::native_clipboard_round_trips_text_on_x11_after_wayland_stall";
        if std::env::var_os("CUA_TEST_CHILD").is_none() {
            let server = Xvfb::start(&[]);
            let dir = tempfile::tempdir().unwrap();
            assert_passes(
                child(test, dir.path())
                    .arg("--ignored")
                    .env("DISPLAY", &server.display)
                    .env("WAYLAND_DISPLAY", "wayland-0"),
            );
            return;
        }
        let dir = PathBuf::from(std::env::var_os("HOME").unwrap());
        let listener = wayland_listener(dir.join("wayland-0"));
        let backend = Arc::new(LinuxClipboard::new());
        assert_stalled(&backend);
        drop(listener.accept().unwrap());
        wait_for_init(&backend);
        round_trip_text_and_file(&backend);
        assert_no_more_connections(&listener);
    }

    #[test]
    #[ignore = "requires an X11 display (run under xvfb-run)"]
    fn native_clipboard_round_trips_text_on_x11() {
        let backend = LinuxClipboard::new();
        let image = tempfile::Builder::new().suffix(".png").tempfile().unwrap();
        assert!(backend.write_image(image.path().to_str().unwrap()).is_err());
        assert_empty(&backend);

        {
            let _display = crate::test_env::unreachable_x11_display();
            assert!(backend.available_formats().is_err());
            assert_empty(&backend);
        }
        for _ in 0..12 {
            let _ = backend.available_formats();
            assert!(matches!(
                backend.shared.0.lock().unwrap().context,
                ContextState::Ready(ClipboardContext::X11(_))
            ));
        }
        assert!(backend
            .with_context::<()>(|_| Err("operation failed".into()))
            .is_err());
        assert!(matches!(
            backend.shared.0.lock().unwrap().context,
            ContextState::Ready(ClipboardContext::X11(_))
        ));
        round_trip_text_and_file(&backend);
    }

    #[test]
    #[ignore = "requires Xvfb"]
    fn native_clipboard_round_trips_text_on_x11_after_unusable_wayland() {
        use std::fs;
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::os::unix::net::UnixDatagram;

        let server = Xvfb::start(&[]);
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path();
        let run = |xdg: &Path, display: &str| {
            let mut command = child(
                "clipboard::tests::native_clipboard_round_trips_text_on_x11",
                runtime,
            );
            command
                .arg("--ignored")
                .env("DISPLAY", &server.display)
                .env("XDG_RUNTIME_DIR", xdg)
                .env("WAYLAND_DISPLAY", display);
            command
        };
        let file = runtime.join("file");
        fs::write(&file, "").unwrap();
        assert_passes(&mut run(&file, "wayland-0"));
        assert_passes(&mut run(runtime, &"w".repeat(120)));
        let silent = UnixListener::bind(runtime.join("silent")).unwrap();
        assert_passes(run(runtime, "silent").env("WAYLAND_SOCKET", "invalid"));
        assert_no_more_connections(&silent);
        assert_passes(&mut run(runtime, "missing"));
        symlink("loop", runtime.join("loop")).unwrap();
        assert_passes(&mut run(runtime, "loop"));
        let _datagram = UnixDatagram::bind(runtime.join("datagram")).unwrap();
        assert_passes(&mut run(runtime, "datagram"));
        drop(UnixListener::bind(runtime.join("closed")).unwrap());
        assert_passes(&mut run(runtime, "closed"));
        let listener = wayland_listener(runtime.join("no-data-control"));
        std::thread::scope(|scope| {
            scope.spawn(|| answer_registry(listener.accept().unwrap().0, false));
            assert_passes(&mut run(runtime, "no-data-control"));
        });
        assert_no_more_connections(&listener);
        if crate::proc_fs::effective_uid() != 0 {
            let path = runtime.join("denied");
            let _listener = UnixListener::bind(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            assert_passes(&mut run(runtime, "denied"));
        }
    }

    #[test]
    #[ignore = "requires a private Wayland display with data control"]
    fn native_clipboard_round_trips_text_on_wayland() {
        let backend = LinuxClipboard::new();
        assert!(backend
            .with_context(|ctx| Ok(matches!(ctx, ClipboardContext::Wayland(_))))
            .unwrap());
        round_trip_text_and_file(&backend);
    }

    fn round_trip_text_and_file(backend: &LinuxClipboard) {
        backend
            .write_text("cua-driver clipboard test".into())
            .unwrap();
        assert_eq!(
            backend.read_text().unwrap().as_deref(),
            Some("cua-driver clipboard test")
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().canonicalize().unwrap().join("Invoice #42.txt");
        std::fs::write(&file, "x").unwrap();
        let file = file.to_str().unwrap();
        backend.write_file_url(file).unwrap();
        let uri = url::Url::from_file_path(file).unwrap().to_string();
        assert!(uri.ends_with("/Invoice%20%2342.txt"), "{uri}");
        let files = backend.with_context(Clipboard::get_files).unwrap();
        assert_eq!(files, [uri]);
        assert_eq!(backend.read_text().unwrap().as_deref(), Some(file));
        let offered = backend.available_formats().unwrap();
        for (target, _) in clipboard_file::formats(Path::new(file)).unwrap() {
            assert!(offered.iter().any(|format| format == target), "{target}");
        }
    }
}
