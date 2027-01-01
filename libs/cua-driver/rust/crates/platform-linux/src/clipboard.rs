// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use clipboard_rs::{
    common::RustImage, Clipboard, ClipboardContent, ClipboardContext, ContentFormat,
};
use cua_driver_core::clipboard::ClipboardBackend;

use crate::clipboard_file;
use crate::wayland::{probe_display_liveness, DisplayLivenessError};

const WAYLAND_LIVENESS_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Default)]
pub struct LinuxClipboard {
    context: Mutex<Option<ClipboardContext>>,
}

impl LinuxClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_context<T>(
        &self,
        op: impl FnOnce(&ClipboardContext) -> clipboard_rs::Result<T>,
    ) -> Result<T, String> {
        let mut guard = self
            .context
            .lock()
            .map_err(|_| "clipboard lock was poisoned".to_owned())?;
        let context = match guard.as_ref() {
            Some(context) => context,
            None => {
                ensure_wayland_live(WAYLAND_LIVENESS_TIMEOUT)?;
                guard.insert(ClipboardContext::new().map_err(|e| e.to_string())?)
            }
        };
        let result = op(context);
        // Keep X11's worker alive. A failed Wayland operation needs a fresh probe.
        if result.is_err() && matches!(context, ClipboardContext::Wayland(_)) {
            *guard = None;
        }
        result.map_err(|e| e.to_string())
    }
}

fn ensure_wayland_live(timeout: Duration) -> Result<(), String> {
    if std::env::var("WAYLAND_SOCKET").is_ok_and(|fd| fd.parse::<i32>().is_ok()) {
        return Err("Wayland clipboard probe does not support inherited WAYLAND_SOCKET".into());
    }
    let Some(display) = std::env::var_os("WAYLAND_DISPLAY") else {
        return Ok(());
    };
    // As in wayland-client, an absolute display replaces the runtime directory.
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default();
    let socket = Path::new(&runtime).join(display);
    if socket.is_absolute() {
        if let Err(DisplayLivenessError::Stalled(e)) = probe_display_liveness(&socket, timeout) {
            return Err(e);
        }
    }
    Ok(())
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
        assert!(backend.context.lock().unwrap().is_none());
    }

    #[test]
    fn inherited_wayland_socket_is_rejected_before_clipboard_init() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;
        use std::time::Instant;

        if std::env::var_os("CUA_TEST_CHILD").is_none() {
            let dir = tempfile::tempdir().unwrap();
            let test =
                "clipboard::tests::inherited_wayland_socket_is_rejected_before_clipboard_init";
            crate::test_env::assert_passes(&mut crate::test_env::child(test, dir.path()));
            return;
        }
        let (client, _silent) = UnixStream::pair().unwrap();
        std::env::set_var("WAYLAND_SOCKET", client.as_raw_fd().to_string());
        let started = Instant::now();
        let error = ensure_wayland_live(WAYLAND_LIVENESS_TIMEOUT).unwrap_err();
        assert_eq!(
            error,
            "Wayland clipboard probe does not support inherited WAYLAND_SOCKET"
        );
        assert!(started.elapsed() < WAYLAND_LIVENESS_TIMEOUT);
        assert!(client.peer_addr().is_ok());
        std::env::set_var("WAYLAND_DISPLAY", "missing");
        assert_eq!(
            ensure_wayland_live(WAYLAND_LIVENESS_TIMEOUT).unwrap_err(),
            error
        );
        std::env::set_var("WAYLAND_SOCKET", "invalid");
        ensure_wayland_live(WAYLAND_LIVENESS_TIMEOUT).unwrap();
    }

    #[test]
    fn stalled_wayland_closes_the_socket_and_retries_even_with_x11() {
        use crate::wayland::fake_pointer::{global_event, message, word};
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::time::Instant;

        if std::env::var_os("CUA_TEST_CHILD").is_none() {
            let test =
                "clipboard::tests::stalled_wayland_closes_the_socket_and_retries_even_with_x11";
            for name in [
                "wayland-0",
                "nested/wayland-0",
                "./nested/wayland-0",
                "absolute",
            ] {
                let dir = tempfile::tempdir().unwrap();
                std::fs::create_dir(dir.path().join("nested")).unwrap();
                let mut child = crate::test_env::child(test, dir.path());
                if name == "absolute" {
                    child
                        .env("WAYLAND_DISPLAY", dir.path().join(name))
                        .env_remove("XDG_RUNTIME_DIR");
                } else {
                    child.env("WAYLAND_DISPLAY", name);
                }
                crate::test_env::assert_passes(
                    child
                        .env("XDG_SESSION_TYPE", "x11")
                        .env("DISPLAY", ":9999999"),
                );
            }
            return;
        }
        let path = PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(std::env::var_os("WAYLAND_DISPLAY").unwrap());
        let listener = UnixListener::bind(path).unwrap();
        let server = std::thread::spawn(move || {
            // Stalled probe, successful retry, clipboard-rs initialization, then a retry after error.
            for (registry, answer) in [(false, false), (false, true), (true, true), (false, false)]
            {
                let mut stream = listener.accept().unwrap().0;
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0; 12];
                if registry {
                    stream.read_exact(&mut request).unwrap();
                    assert_eq!(word(&request, 1), (12 << 16) | 1);
                    let global =
                        global_event(word(&request, 2), 1, "zwlr_data_control_manager_v1", 1);
                    stream.write_all(&global).unwrap();
                }
                stream.read_exact(&mut request).unwrap();
                assert_eq!(word(&request, 1), 12 << 16, "expected only wl_display.sync");
                if answer {
                    stream
                        .write_all(&message(word(&request, 2), 0, &[0; 4]))
                        .unwrap();
                }
                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            }
        });
        let backend = LinuxClipboard::new();
        let stalled = || {
            let started = Instant::now();
            let error = backend.with_context(|_| Ok(())).unwrap_err();
            assert!(started.elapsed() < Duration::from_millis(800));
            assert!(
                error.contains("Wayland clipboard probe timed out"),
                "{error}"
            );
            assert!(!error.contains("niri"));
            assert!(backend.context.lock().unwrap().is_none());
        };
        stalled();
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
        stalled();
        server.join().unwrap();
    }

    #[test]
    #[ignore = "requires an X11 display (run under xvfb-run)"]
    fn native_clipboard_round_trips_text_on_x11() {
        let backend = LinuxClipboard::new();
        let image = tempfile::Builder::new().suffix(".png").tempfile().unwrap();
        assert!(backend.write_image(image.path().to_str().unwrap()).is_err());
        assert!(backend.context.lock().unwrap().is_none());

        {
            let _display = crate::test_env::unreachable_x11_display();
            assert!(backend.available_formats().is_err());
            assert!(backend.context.lock().unwrap().is_none());
        }
        for _ in 0..12 {
            let _ = backend.available_formats();
            assert!(matches!(
                backend.context.lock().unwrap().as_ref(),
                Some(ClipboardContext::X11(_))
            ));
        }
        assert!(backend
            .with_context::<()>(|_| Err("operation failed".into()))
            .is_err());
        assert!(matches!(
            backend.context.lock().unwrap().as_ref(),
            Some(ClipboardContext::X11(_))
        ));
        round_trip_text_and_file(&backend);
    }

    #[test]
    #[ignore = "requires Xvfb"]
    fn native_clipboard_round_trips_text_on_x11_after_unusable_wayland() {
        use crate::test_env::{assert_passes, child, Xvfb};
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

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
        assert_passes(run(runtime, "missing").env("WAYLAND_SOCKET", "invalid"));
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
