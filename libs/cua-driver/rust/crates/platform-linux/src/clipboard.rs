// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use clipboard_rs::{
    common::RustImage, Clipboard, ClipboardContent, ClipboardContext, ContentFormat,
};
use cua_driver_core::clipboard::ClipboardBackend;
use wl_clipboard_rs::{
    copy::{self, MimeSource, MimeType, Options, Source},
    paste::{self, ClipboardType, Seat},
};

use crate::clipboard_file;
use crate::wayland::{probe_data_control, DataControlSupport};

const WAYLAND_INIT_TIMEOUT: Duration = Duration::from_millis(250);

enum Backend {
    Wayland,
    X11(ClipboardContext),
}

#[derive(Default)]
pub struct LinuxClipboard {
    backend: Mutex<Option<Backend>>,
}

impl LinuxClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_backend<T>(&self, op: impl FnOnce(&Backend) -> Result<T, String>) -> Result<T, String> {
        let mut guard = self
            .backend
            .lock()
            .map_err(|_| "clipboard lock was poisoned".to_owned())?;
        let backend = match guard.as_ref() {
            Some(backend) => backend,
            None => guard.insert(init_backend(WAYLAND_INIT_TIMEOUT)?),
        };
        op(backend)
    }
}

fn probe_wayland_env(timeout: Duration) -> DataControlSupport {
    let Some(display) = std::env::var_os("WAYLAND_DISPLAY") else {
        return DataControlSupport::Unavailable;
    };
    if let Ok(socket_fd) = std::env::var("WAYLAND_SOCKET") {
        return if socket_fd.parse::<i32>().is_ok() {
            DataControlSupport::Stalled(
                "Wayland clipboard probe does not support inherited WAYLAND_SOCKET".into(),
            )
        } else {
            DataControlSupport::Unavailable
        };
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default();
    let socket = Path::new(&runtime).join(display);
    if !socket.is_absolute() {
        return DataControlSupport::Unavailable;
    }
    probe_data_control(&socket, timeout)
}

fn init_backend(timeout: Duration) -> Result<Backend, String> {
    match probe_wayland_env(timeout) {
        DataControlSupport::Supported => Ok(Backend::Wayland),
        DataControlSupport::Stalled(message) => Err(message),
        DataControlSupport::Unavailable => ClipboardContext::new()
            .map(Backend::X11)
            .map_err(|e| e.to_string()),
    }
}

fn wayland_write(sources: Vec<MimeSource>) -> Result<(), String> {
    let mut opts = Options::new();
    opts.foreground(false);
    opts.clipboard(copy::ClipboardType::Regular);
    opts.copy_multi(sources).map_err(|e| e.to_string())
}

fn wayland_available_formats() -> Result<Vec<String>, String> {
    paste::get_mime_types(ClipboardType::Regular, Seat::Unspecified)
        .map(|mimes| mimes.into_iter().collect())
        .map_err(|e| e.to_string())
}

fn wayland_read_text() -> Result<Option<String>, String> {
    let Ok(mimes) = paste::get_mime_types(ClipboardType::Regular, Seat::Unspecified) else {
        return Ok(None);
    };
    if !mimes.iter().any(|m| m.starts_with("text/plain")) {
        return Ok(None);
    }
    match paste::get_contents(
        ClipboardType::Regular,
        Seat::Unspecified,
        paste::MimeType::Text,
    ) {
        Ok((mut pipe, _)) => {
            let mut buffer = Vec::new();
            pipe.read_to_end(&mut buffer).map_err(|e| e.to_string())?;
            String::from_utf8(buffer)
                .map(Some)
                .map_err(|e| e.to_string())
        }
        Err(paste::Error::ClipboardEmpty | paste::Error::NoMimeType) => Ok(None),
        Err(e) => Err(e.to_string()),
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
        self.with_backend(|backend| match backend {
            Backend::Wayland => wayland_available_formats(),
            Backend::X11(ctx) => ctx.available_formats().map_err(|e| e.to_string()),
        })
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        self.with_backend(|backend| match backend {
            Backend::Wayland => wayland_read_text(),
            Backend::X11(ctx) => {
                if ctx.has(ContentFormat::Text) {
                    ctx.get_text().map(Some).map_err(|e| e.to_string())
                } else {
                    Ok(None)
                }
            }
        })
    }

    fn write_text(&self, text: String) -> Result<(), String> {
        self.with_backend(|backend| match backend {
            Backend::Wayland => wayland_write(vec![MimeSource {
                source: Source::Bytes(text.into_bytes().into_boxed_slice()),
                mime_type: MimeType::Text,
            }]),
            Backend::X11(ctx) => ctx.set_text(text).map_err(|e| e.to_string()),
        })
    }

    fn write_image(&self, absolute_path: &str) -> Result<(), String> {
        let path = absolute_existing_file(absolute_path)?;
        let image = clipboard_rs::RustImageData::from_path(&path.to_string_lossy())
            .map_err(|e| e.to_string())?;
        self.with_backend(|backend| match backend {
            Backend::Wayland => {
                let bytes = image.to_png().map_err(|e| e.to_string())?;
                wayland_write(vec![MimeSource {
                    source: Source::Bytes(bytes.get_bytes().into()),
                    mime_type: MimeType::Specific("image/png".to_owned()),
                }])
            }
            Backend::X11(ctx) => ctx.set_image(image).map_err(|e| e.to_string()),
        })
    }

    fn write_file_url(&self, absolute_path: &str) -> Result<(), String> {
        // Not `set_files`: it writes the path into the URI without encoding it.
        let path = absolute_existing_file(absolute_path)?;
        let formats = clipboard_file::formats(&path)?;
        self.with_backend(|backend| match backend {
            Backend::Wayland => wayland_write(
                formats
                    .into_iter()
                    .map(|(target, contents)| MimeSource {
                        source: Source::Bytes(contents.into_boxed_slice()),
                        mime_type: MimeType::Specific(target.to_owned()),
                    })
                    .collect(),
            ),
            Backend::X11(ctx) => {
                let contents = formats
                    .into_iter()
                    .map(|(target, contents)| ClipboardContent::Other(target.to_owned(), contents))
                    .collect();
                ctx.set(contents).map_err(|e| e.to_string())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::{assert_passes, child, Xvfb};
    use crate::wayland::fake_pointer::{global_event, message, word};
    use std::io::Write;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::Instant;

    fn assert_empty(backend: &LinuxClipboard) {
        assert!(backend.backend.lock().unwrap().is_none());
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

    fn assert_no_more_connections(listener: &UnixListener) {
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn stalled_wayland_probe_closes_socket_and_recovers() {
        use std::os::fd::IntoRawFd;
        if std::env::var_os("CUA_TEST_CHILD").is_none() {
            let test = "clipboard::tests::stalled_wayland_probe_closes_socket_and_recovers";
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
        if name == "inherited" {
            let (client, _server) = UnixStream::pair().unwrap();
            std::env::set_var("WAYLAND_SOCKET", client.into_raw_fd().to_string());
            let started = Instant::now();
            let err = LinuxClipboard::new().write_text("x".into()).unwrap_err();
            assert!(err.contains("WAYLAND_SOCKET"), "{err}");
            assert!(started.elapsed() < Duration::from_millis(100));
            return;
        }
        if name == "backlog" {
            socket2::SockRef::from(&listener).listen(0).unwrap();
            let _queued = UnixStream::connect(&path).unwrap();
            let started = Instant::now();
            let err = LinuxClipboard::new().write_text("x".into()).unwrap_err();
            assert!(err.contains("Wayland clipboard probe"), "{err}");
            assert!(started.elapsed() < Duration::from_millis(800));
            return;
        }
        let server = std::thread::spawn(move || {
            let mut silent = listener.accept().unwrap().0;
            silent
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut requests = [0; 24];
            silent.read_exact(&mut requests).unwrap();
            assert_eq!(silent.read(&mut [0]).unwrap(), 0);
            let live = listener.accept().unwrap().0;
            answer_registry(live, true);
            assert_no_more_connections(&listener);
        });
        let backend = LinuxClipboard::new();
        let started = Instant::now();
        let err = backend.write_text("never sent".into()).unwrap_err();
        assert_eq!(err, "Wayland clipboard initialization timed out");
        assert!(started.elapsed() < Duration::from_millis(800));
        assert_empty(&backend);
        assert!(backend
            .with_backend(|b| Ok(matches!(b, Backend::Wayland)))
            .unwrap());
        assert_eq!(
            backend
                .with_backend::<()>(|_| Err("operation failed".into()))
                .unwrap_err(),
            "operation failed"
        );
        assert!(matches!(
            backend.backend.lock().unwrap().as_ref(),
            Some(Backend::Wayland)
        ));
        server.join().unwrap();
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
                backend.backend.lock().unwrap().as_ref(),
                Some(Backend::X11(_))
            ));
        }
        assert!(backend
            .with_backend::<()>(|_| Err("operation failed".into()))
            .is_err());
        assert!(matches!(
            backend.backend.lock().unwrap().as_ref(),
            Some(Backend::X11(_))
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
            .with_backend(|b| Ok(matches!(b, Backend::Wayland)))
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
        let files = backend
            .with_backend(|b| match b {
                Backend::Wayland => {
                    let (mut pipe, _) = paste::get_contents(
                        ClipboardType::Regular,
                        Seat::Unspecified,
                        paste::MimeType::Specific("text/uri-list"),
                    )
                    .map_err(|e| e.to_string())?;
                    let mut buf = Vec::new();
                    pipe.read_to_end(&mut buf).map_err(|e| e.to_string())?;
                    Ok(String::from_utf8_lossy(&buf)
                        .lines()
                        .map(|l| l.trim_end_matches('\r').to_owned())
                        .filter(|l| l.starts_with("file://"))
                        .collect())
                }
                Backend::X11(ctx) => ctx.get_files().map_err(|e| e.to_string()),
            })
            .unwrap();
        assert_eq!(files, [uri]);
        assert_eq!(backend.read_text().unwrap().as_deref(), Some(file));
        let offered = backend.available_formats().unwrap();
        for (target, _) in clipboard_file::formats(Path::new(file)).unwrap() {
            assert!(offered.iter().any(|format| format == target), "{target}");
        }
    }
}
