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
use crate::wayland_display::resolve_socket_path;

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
        op: impl FnOnce(&ClipboardContext) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut guard = self
            .context
            .lock()
            .map_err(|_| "clipboard lock was poisoned".to_owned())?;
        // X11 owns a persistent worker. Wayland reconnects on every operation.
        if !matches!(guard.as_ref(), Some(ClipboardContext::X11(_))) {
            ensure_wayland_live(WAYLAND_LIVENESS_TIMEOUT)?;
        }
        let context = match guard.as_ref() {
            Some(context) => context,
            None => guard.insert(ClipboardContext::new().map_err(|e| e.to_string())?),
        };
        op(context)
    }
}

fn ensure_wayland_live(timeout: Duration) -> Result<(), String> {
    let Some(display) = std::env::var_os("WAYLAND_DISPLAY") else {
        return Ok(());
    };
    let Ok(socket) = resolve_socket_path(
        false,
        Some(&display),
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
    ) else {
        return Ok(());
    };
    match probe_display_liveness(&socket, timeout) {
        Ok(()) | Err(DisplayLivenessError::Unavailable) => Ok(()),
        Err(DisplayLivenessError::Stalled(message)) => Err(message),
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
        self.with_context(|ctx| ctx.available_formats().map_err(|e| e.to_string()))
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        self.with_context(|ctx| {
            if ctx.has(ContentFormat::Text) {
                ctx.get_text().map(Some).map_err(|e| e.to_string())
            } else {
                Ok(None)
            }
        })
    }

    fn write_text(&self, text: String) -> Result<(), String> {
        self.with_context(|ctx| ctx.set_text(text).map_err(|e| e.to_string()))
    }

    fn write_image(&self, absolute_path: &str) -> Result<(), String> {
        let path = absolute_existing_file(absolute_path)?;
        let image = clipboard_rs::RustImageData::from_path(&path.to_string_lossy())
            .map_err(|e| e.to_string())?;
        self.with_context(|ctx| ctx.set_image(image).map_err(|e| e.to_string()))
    }

    fn write_file_url(&self, absolute_path: &str) -> Result<(), String> {
        // Not `set_files`: it writes the path into the URI without encoding it.
        let path = absolute_existing_file(absolute_path)?;
        let contents = clipboard_file::formats(&path)?
            .into_iter()
            .map(|(target, contents)| ClipboardContent::Other(target.to_owned(), contents))
            .collect();
        self.with_context(|ctx| ctx.set(contents).map_err(|e| e.to_string()))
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
    fn stalled_wayland_closes_the_socket_and_retries_even_with_x11() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::time::Instant;

        if std::env::var_os("CUA_TEST_CHILD").is_some() {
            let timeout = Duration::from_millis(100);
            let started = Instant::now();
            let error = ensure_wayland_live(timeout).unwrap_err();
            assert!(started.elapsed() < Duration::from_millis(800));
            assert!(
                error.contains("Wayland clipboard probe timed out"),
                "{error}"
            );
            assert!(!error.contains("niri"));
            ensure_wayland_live(timeout).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join("wayland-0")).unwrap();
        let server = std::thread::spawn(move || {
            for answer in [false, true] {
                let mut stream = listener.accept().unwrap().0;
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                // wl_display.get_registry followed by wl_display.sync.
                let mut requests = [0; 24];
                stream.read_exact(&mut requests).unwrap();
                if answer {
                    let callback = u32::from_ne_bytes(requests[20..].try_into().unwrap());
                    let done = [callback, 12 << 16, 0].map(u32::to_ne_bytes);
                    stream.write_all(done.as_flattened()).unwrap();
                }
                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            }
        });
        let test = "clipboard::tests::stalled_wayland_closes_the_socket_and_retries_even_with_x11";
        let mut child = crate::test_env::child(test, dir.path());
        crate::test_env::assert_passes(
            child
                .env("WAYLAND_DISPLAY", "wayland-0")
                .env("XDG_SESSION_TYPE", "x11")
                .env("DISPLAY", ":9999999"),
        );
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
        round_trip_text_and_file(&backend);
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
        let files = backend
            .with_context(|ctx| ctx.get_files().map_err(|e| e.to_string()))
            .unwrap();
        assert_eq!(files, [uri]);
        assert_eq!(backend.read_text().unwrap().as_deref(), Some(file));
        let offered = backend.available_formats().unwrap();
        for (target, _) in clipboard_file::formats(Path::new(file)).unwrap() {
            assert!(offered.iter().any(|format| format == target), "{target}");
        }
    }
}
