// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::{path::Path, sync::Mutex};

use clipboard_rs::{common::RustImage, Clipboard, ClipboardContext, ContentFormat};
use cua_driver_core::clipboard::ClipboardBackend;

use crate::drive_path::shell_path;

pub struct WindowsClipboard {
    context: Result<Mutex<ClipboardContext>, String>,
}

impl WindowsClipboard {
    pub fn new() -> Self {
        Self {
            context: ClipboardContext::new()
                .map(Mutex::new)
                .map_err(|error| error.to_string()),
        }
    }

    fn context(&self) -> Result<std::sync::MutexGuard<'_, ClipboardContext>, String> {
        self.context
            .as_ref()
            .map_err(Clone::clone)?
            .lock()
            .map_err(|_| "clipboard lock was poisoned".to_owned())
    }
}

fn absolute_existing_file(path: &str) -> Result<String, String> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err("clipboard file paths must be absolute".into());
    }
    let canonical = path.canonicalize().map_err(|error| error.to_string())?;
    if !canonical.is_file() {
        return Err("clipboard path must identify an existing file".into());
    }
    Ok(canonical.to_string_lossy().into_owned())
}

/// The path to put in the clipboard's file list, which other programs read.
fn pasteable_file(path: &str) -> Result<String, String> {
    let canonical = absolute_existing_file(path)?;
    shell_path(&canonical, |plain| {
        Path::new(plain)
            .canonicalize()
            .is_ok_and(|resolved| resolved.as_os_str() == canonical.as_str())
    })
    .ok_or_else(|| "clipboard file has no path that other programs can open".into())
}

impl ClipboardBackend for WindowsClipboard {
    fn available_formats(&self) -> Result<Vec<String>, String> {
        self.context()?
            .available_formats()
            .map_err(|e| e.to_string())
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        let context = self.context()?;
        if context.has(ContentFormat::Text) {
            context.get_text().map(Some).map_err(|e| e.to_string())
        } else {
            Ok(None)
        }
    }

    fn write_text(&self, text: String) -> Result<(), String> {
        self.context()?.set_text(text).map_err(|e| e.to_string())
    }

    fn write_image(&self, absolute_path: &str) -> Result<(), String> {
        let path = absolute_existing_file(absolute_path)?;
        let image = clipboard_rs::RustImageData::from_path(&path).map_err(|e| e.to_string())?;
        self.context()?.set_image(image).map_err(|e| e.to_string())
    }

    fn write_file_url(&self, absolute_path: &str) -> Result<(), String> {
        let path = pasteable_file(absolute_path)?;
        self.context()?
            .set_files(vec![path])
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_relative_local_paths_before_clipboard_access() {
        let backend = WindowsClipboard {
            context: Err("unexpected clipboard access".into()),
        };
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
    fn pasteable_file_is_a_plain_path_to_the_same_file() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("report.txt");
        std::fs::write(&file, "report").unwrap();
        let canonical = file.canonicalize().unwrap();
        for input in [&file, &canonical] {
            let path = pasteable_file(input.to_str().unwrap()).unwrap();
            assert!(!path.starts_with(r"\\?"), "{path}");
            assert_eq!(Path::new(&path).canonicalize().unwrap(), canonical);
        }
    }

    #[test]
    fn pasteable_file_refuses_a_name_that_plain_paths_cannot_express() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::write(root.join("report"), "another file").unwrap();
        let dotted = root.join("report.");
        std::fs::write(&dotted, "report").unwrap();
        let result = pasteable_file(dotted.to_str().unwrap());
        // Plain paths cannot delete it either, so remove it before asserting.
        std::fs::remove_file(&dotted).unwrap();
        assert!(result.unwrap_err().contains("no path"));
    }

    #[test]
    fn native_clipboard_round_trips_text_and_file_when_opted_in() {
        // Overwrites the system clipboard, so it runs only where a job opts
        // in explicitly. `CI` alone is not enough: developers export it too.
        if std::env::var_os("CUA_TEST_ALLOW_CLIPBOARD").as_deref()
            != Some(std::ffi::OsStr::new("1"))
        {
            return;
        }
        let backend = WindowsClipboard::new();
        backend
            .write_text("cua-driver clipboard test".into())
            .unwrap();
        assert_eq!(
            backend.read_text().unwrap().as_deref(),
            Some("cua-driver clipboard test")
        );

        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("report.txt");
        std::fs::write(&file, "report").unwrap();
        backend.write_file_url(file.to_str().unwrap()).unwrap();
        let files = backend.context().unwrap().get_files().unwrap();
        assert_eq!(files.len(), 1);
        assert!(!files[0].starts_with(r"\\?"), "{}", files[0]);
        assert_eq!(
            Path::new(&files[0]).canonicalize().unwrap(),
            file.canonicalize().unwrap()
        );
    }
}
