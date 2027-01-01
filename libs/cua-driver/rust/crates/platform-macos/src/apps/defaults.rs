// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! LaunchServices handlers and regular NSWorkspace applications. No open
//! events, Accessibility requests, temporary documents or shell helpers.

use super::{
    installed_scan_roots, list_running_apps_native, plist_string, process_exists, read_bundle_plist,
};
use cua_driver_core::default_apps::{Candidate, Category, DiscoveryCache, HANDLERS};
use objc2::{
    class, msg_send_id,
    rc::{autoreleasepool, Retained},
    runtime::AnyObject,
};
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSString, NSURL};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

#[link(name = "UniformTypeIdentifiers", kind = "framework")]
extern "C" {}

pub(crate) fn candidates() -> Arc<[Candidate]> {
    static CACHE: DiscoveryCache = DiscoveryCache::new();
    CACHE.get((), fresh_candidates)
}

pub(crate) fn fresh_candidates() -> Vec<Candidate> {
    autoreleasepool(|_| discover())
}

fn handler(workspace: &NSWorkspace, association: &str) -> Option<PathBuf> {
    // SAFETY: the missing typed bindings are public class and instance
    // methods returning nullable objects. Retain both across the message send.
    let url = unsafe {
        if let Some(ext) = association.strip_prefix('.') {
            let ext = NSString::from_str(ext);
            let ty: Option<Retained<AnyObject>> =
                msg_send_id![class!(UTType), typeWithFilenameExtension: &*ext];
            let url: Option<Retained<NSURL>> =
                msg_send_id![workspace, URLForApplicationToOpenContentType: &*ty?];
            url?
        } else {
            let url = match association {
                "https" => "https://example.invalid",
                "mailto" => "mailto:",
                _ => return None,
            };
            let url = NSURL::URLWithString(&NSString::from_str(url))?;
            workspace.URLForApplicationToOpenURL(&url)?
        }
    };
    Some(PathBuf::from(unsafe { url.path()? }.to_string()))
}

fn bundle(path: &Path) -> Option<Candidate> {
    let file = path.join("Contents/Info.plist");
    let metadata = std::fs::metadata(&file).ok()?;
    if !metadata.is_file() || metadata.len() > 2 * 1024 * 1024 {
        return None;
    }
    let info = read_bundle_plist(&file)?;
    let id = plist_string(&info, "CFBundleIdentifier")?;
    let stem = path.file_stem()?.to_str()?;
    let name = plist_string(&info, "CFBundleDisplayName")
        .or_else(|| plist_string(&info, "CFBundleName"))
        .unwrap_or_else(|| stem.to_owned());
    let mut app = Candidate::new(name, id);
    app.stock |= app.identifier.starts_with("com.apple.");
    app.alias(stem.to_owned());
    for key in ["CFBundleName", "CFBundleExecutable"] {
        if let Some(name) = plist_string(&info, key) {
            app.alias(name);
        }
    }
    Some(app)
}

fn discover() -> Vec<Candidate> {
    let workspace = unsafe { NSWorkspace::sharedWorkspace() };
    let mut paths = BTreeMap::<PathBuf, Vec<Category>>::new();
    for &(association, _, kind) in HANDLERS {
        if let Some(path) = handler(&workspace, association) {
            paths.entry(path).or_default().push(kind);
        }
    }
    for dir in installed_scan_roots() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten().take(512) {
            let path = entry.path();
            if !path.extension().is_some_and(|ext| ext == "app") {
                continue;
            }
            // The system volume contains many unrelated utilities. Only
            // inspect its known fallbacks, handlers and running regular apps.
            if path.starts_with("/System/Applications")
                && !path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(Candidate::recognizes)
            {
                continue;
            }
            paths.entry(path).or_default();
        }
    }
    let running = list_running_apps_native();
    for app in &running {
        if let Some(path) = &app.launch_path {
            paths.entry(path.into()).or_default();
        }
    }
    let mut apps = BTreeMap::<String, Candidate>::new();
    for (path, handlers) in paths {
        let Some(mut app) = bundle(&path) else {
            continue;
        };
        app.handlers = handlers;
        let id = app.identifier.to_ascii_lowercase();
        if let Some(existing) = apps.get_mut(&id) {
            existing.alias(app.name);
            existing.aliases.extend(app.aliases);
            existing.handlers.extend(app.handlers);
        } else {
            apps.insert(id, app);
        }
    }
    for app in running {
        // Daemons without a main run loop can retain a terminated app in
        // NSWorkspace. Confirm that the PID is still live.
        let Some(id) = app.bundle_id else { continue };
        if process_exists(app.pid).is_err() {
            continue;
        }
        let candidate = apps
            .entry(id.to_ascii_lowercase())
            .or_insert_with(|| Candidate::new(app.name.clone(), id));
        let original = std::mem::replace(&mut candidate.name, app.name);
        candidate.alias(original);
        candidate.active |= app.active;
        candidate.pids.push(app.pid as u32);
    }
    apps.into_values().filter(Candidate::relevant).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renamed_bundle_keeps_native_id_and_executable_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Renamed.app");
        std::fs::create_dir_all(path.join("Contents")).unwrap();
        std::fs::write(
            path.join("Contents/Info.plist"),
            r#"<plist version="1.0"><dict>
          <key>CFBundleIdentifier</key><string>com.mitchellh.ghostty</string>
          <key>CFBundleDisplayName</key><string>My shell</string>
          <key>CFBundleExecutable</key><string>custom-shell</string>
        </dict></plist>"#,
        )
        .unwrap();
        let app = bundle(&path).unwrap();
        assert_eq!(app.name, "My shell");
        assert_eq!(app.category, Some(Category::Terminal));
        assert!(app.aliases.contains(&"custom-shell".to_string()));
        assert!(app.aliases.contains(&"Renamed".to_string()));
    }
}
