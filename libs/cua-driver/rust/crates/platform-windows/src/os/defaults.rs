// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows associations, window owners and application shortcuts. An AUMID
//! identifies packaged handlers. Desktop handlers can expose just an image.

use crate::win32;
use cua_driver_core::default_apps::{Candidate, DiscoveryCache, HANDLERS};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};
use windows::{
    core::{HSTRING, PCWSTR, PWSTR},
    Win32::UI::{
        Shell::{
            AssocQueryStringW, ASSOCF_IS_PROTOCOL, ASSOCF_NOTRUNCATE, ASSOCSTR, ASSOCSTR_APPID,
            ASSOCSTR_EXECUTABLE, ASSOCSTR_FRIENDLYAPPNAME,
        },
        WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
    },
};

pub(super) fn candidates() -> Arc<[Candidate]> {
    static CACHE: DiscoveryCache = DiscoveryCache::new();
    CACHE.get((), fresh_candidates)
}

fn association(key: &str, field: ASSOCSTR) -> Option<String> {
    let mut flags = ASSOCF_NOTRUNCATE;
    if !key.starts_with('.') {
        flags |= ASSOCF_IS_PROTOCOL;
    }
    let key = HSTRING::from(key);
    let mut buffer = [0u16; 4096];
    let mut len = buffer.len() as u32;
    // SAFETY: key and buffer live through the call. NOTRUNCATE rejects
    // incomplete strings, which must never be used for exclusion checks.
    unsafe {
        AssocQueryStringW(
            flags,
            field,
            PCWSTR(key.as_ptr()),
            PCWSTR::null(),
            Some(PWSTR(buffer.as_mut_ptr())),
            &mut len,
        )
        .ok()
        .ok()?;
    }
    let end = buffer.iter().position(|&unit| unit == 0)?;
    let value = String::from_utf16(&buffer[..end]).ok()?;
    (!value.is_empty()).then_some(value)
}

fn basename(path: &str) -> Option<String> {
    Some(Path::new(path).file_name()?.to_str()?.to_owned())
}

fn candidate(
    app_id: Option<String>,
    image: Option<String>,
    name: Option<String>,
) -> Option<Candidate> {
    let exe = image.as_deref().and_then(basename);
    let id = app_id
        .filter(|s| !s.contains(['/', '\\']))
        .or_else(|| exe.clone())?;
    let name = name.or_else(|| Some(Path::new(exe.as_ref()?).file_stem()?.to_str()?.to_owned()))?;
    let mut app = Candidate::new(name, id);
    if let Some((family, _)) = app.identifier.split_once('!') {
        app.aliases.push(family.to_owned());
    }
    if let Some(exe) = exe {
        if exe.eq_ignore_ascii_case("wt.exe") || exe.eq_ignore_ascii_case("WindowsTerminal.exe") {
            app.alias("WindowsTerminal.exe".into());
            app.alias("wt.exe".into());
            app.alias("Microsoft.WindowsTerminal_8wekyb3d8bbwe".into());
        }
        app.alias(exe);
    }
    Some(app)
}

// Combine the handler, process and shortcut identities before applying a
// policy. In particular an AUMID and its .exe cannot be ranked separately.
fn merge(apps: &mut Vec<Candidate>, mut app: Candidate) {
    let matches = |a: &Candidate| {
        a.identifier.eq_ignore_ascii_case(&app.identifier)
            || a.aliases
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&app.identifier))
            || app
                .aliases
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&a.identifier))
            // A desktop handler and a packaged window can publish different
            // IDs for the same image. Never join two packaged apps by host.
            || (a.identifier.contains('!') != app.identifier.contains('!')
                && a.aliases.iter().any(|exe| {
                    exe.to_ascii_lowercase().ends_with(".exe")
                        && !exe.eq_ignore_ascii_case("ApplicationFrameHost.exe")
                        && app.aliases.iter().any(|s| s.eq_ignore_ascii_case(exe))
                }))
    };
    if let Some(existing) = apps.iter_mut().find(|a| matches(a)) {
        if app.identifier.contains('!') && !existing.identifier.contains('!') {
            std::mem::swap(&mut existing.identifier, &mut app.identifier);
        }
        existing.alias(app.name);
        existing.alias(app.identifier);
        existing.aliases.extend(app.aliases);
        existing.handlers.extend(app.handlers);
        existing.pids.extend(app.pids);
        existing.active |= app.active;
    } else if app.relevant() {
        apps.push(app);
    }
}

fn handler(protocol: &str) -> Option<Candidate> {
    candidate(
        association(protocol, ASSOCSTR_APPID),
        association(protocol, ASSOCSTR_EXECUTABLE),
        association(protocol, ASSOCSTR_FRIENDLYAPPNAME),
    )
}

pub(super) fn handles_urls(identifier: &str, urls: &[String]) -> bool {
    urls.iter().all(|url| {
        url.split_once(':').is_some_and(|(scheme, _)| {
            handler(scheme).is_some_and(|app| app.identifier.eq_ignore_ascii_case(identifier))
        })
    })
}

pub(super) fn fresh_candidates() -> Vec<Candidate> {
    let mut apps = Vec::new();
    for &(key, _, kind) in HANDLERS {
        if let Some(mut app) = handler(key) {
            app.handlers.push(kind);
            merge(&mut apps, app);
        }
    }

    // Prefer a handler or shortcut's display name over a process image stem.
    // A recognizable shortcut can also identify an otherwise unknown process.
    for shortcut in win32::installed_apps::scan_start_menu(Some(Candidate::recognizes)) {
        if let Some(app) = candidate(None, Some(shortcut.bundle_id), Some(shortcut.name)) {
            merge(&mut apps, app);
        }
    }
    let mut foreground = 0;
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut foreground));
    }
    let mut seen = HashSet::new();
    for (owner, hwnd) in win32::windows::visible_app_owners() {
        let hosted = win32::windows::hosted_app_pid(owner, hwnd);
        let pid = hosted.unwrap_or(owner);
        if !seen.insert(pid) {
            continue;
        }
        let package = win32::process_package_identity(pid);
        if let Some(mut app) = candidate(
            package.app_user_model_id,
            win32::apps::process_executable_path(pid),
            None,
        ) {
            app.aliases.extend(package.family_name);
            app.pids.push(pid);
            if hosted.is_some() {
                app.pids.push(owner);
                app.aliases.push("ApplicationFrameHost.exe".into());
            }
            app.active = foreground == owner;
            merge(&mut apps, app);
        }
    }
    // Store apps can register executable aliases without a .lnk file.
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let dir = PathBuf::from(local).join("Microsoft/WindowsApps");
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten().take(512) {
                let exe = entry.file_name().to_string_lossy().into_owned();
                if exe.to_ascii_lowercase().ends_with(".exe") {
                    let name = exe
                        .eq_ignore_ascii_case("wt.exe")
                        .then(|| "Windows Terminal".into());
                    if let Some(app) = candidate(None, Some(exe), name) {
                        merge(&mut apps, app);
                    }
                }
            }
        }
    }
    apps
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::{
        default_apps::{select, Category},
        CaptureFilter,
    };

    #[test]
    fn a_packaged_window_also_protects_the_desktop_handler_for_that_image() {
        let mut handler = candidate(
            Some("Reader.Desktop".into()),
            Some(r"C:\Apps\Reader.exe".into()),
            Some("Document Reader".into()),
        )
        .unwrap();
        handler.handlers.push(Category::Pdf);
        let mut apps = vec![handler];
        let mut window = candidate(
            Some("Example.Reader_123!App".into()),
            Some("reader.exe".into()),
            None,
        )
        .unwrap();
        window.pids.push(42);
        merge(&mut apps, window);
        let app = select(&apps, &CaptureFilter::default()).pdf.unwrap();
        assert_eq!(app.name, "Document Reader");
        assert_eq!(app.identifier, "Example.Reader_123!App");
        for alias in ["Reader.Desktop", "Example.Reader_123", "reader.exe"] {
            let filter = CaptureFilter {
                exclude_bundle_ids: vec![alias.into()],
                ..Default::default()
            };
            assert!(select(&apps, &filter).pdf.is_none());
        }
    }

    #[test]
    fn packaged_handler_uses_aumid_and_checks_every_identity() {
        let mut app = candidate(
            Some("Example.Reader_123!App".into()),
            Some(r"C:\Programs\Reader.exe".into()),
            Some("Reader".into()),
        )
        .unwrap();
        app.handlers.push(Category::Pdf);
        let mut apps = vec![app];
        let mut running = candidate(None, Some("reader.exe".into()), None).unwrap();
        running.pids.push(93);
        merge(&mut apps, running);
        let defaults = select(&apps, &CaptureFilter::default());
        assert_eq!(defaults.pdf.unwrap().identifier, "Example.Reader_123!App");
        for alias in ["Example.Reader_123", "Reader.exe", "Example.Reader_123!App"] {
            let filter = CaptureFilter {
                exclude_bundle_ids: vec![alias.into()],
                ..Default::default()
            };
            assert!(select(&apps, &filter).pdf.is_none());
        }
        assert!(select(
            &apps,
            &CaptureFilter {
                exclude_pids: vec![93],
                ..Default::default()
            }
        )
        .pdf
        .is_none());
    }
}
