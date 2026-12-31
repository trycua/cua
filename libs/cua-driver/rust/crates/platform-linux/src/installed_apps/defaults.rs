// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Direct XDG MIME and desktop-entry lookup. Never execute a desktop entry,
//! start a desktop helper, or require a working display server for this read.

use super::{
    bool_key, desktop_file_id, extract_desktop_entry_section, string_key, xdg_application_dirs,
};
use crate::foreign_toplevel_pid::{is_non_window_helper_process, ProcessCandidate};
use cua_driver_core::default_apps::{Candidate, Category, DiscoveryCache, HANDLERS};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, PartialEq)]
struct Xdg {
    config: Vec<PathBuf>,
    applications: Vec<PathBuf>,
    desktops: Vec<String>,
    locale: Option<String>,
}

impl Xdg {
    fn current() -> Self {
        let home = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")));
        let dirs = env::var_os("XDG_CONFIG_DIRS")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/etc/xdg".into());
        Self {
            config: home
                .into_iter()
                .chain(env::split_paths(&dirs))
                .filter(|p| p.is_absolute())
                .take(32)
                .collect(),
            applications: xdg_application_dirs()
                .into_iter()
                .filter(|p| p.is_absolute())
                .take(32)
                .collect(),
            desktops: env::var("XDG_CURRENT_DESKTOP")
                .unwrap_or_default()
                .split(':')
                .filter(|s| !s.is_empty() && !s.contains('/'))
                .take(8)
                .map(str::to_ascii_lowercase)
                .collect(),
            locale: env::var("LANG").ok(),
        }
    }
}

pub(crate) fn candidates() -> Arc<[Candidate]> {
    static CACHE: DiscoveryCache<Xdg> = DiscoveryCache::new();
    let xdg = Xdg::current();
    CACHE.get(xdg.clone(), move || discover(&xdg))
}

pub(crate) fn fresh_candidates() -> Vec<Candidate> {
    discover(&Xdg::current())
}

fn discover(xdg: &Xdg) -> Vec<Candidate> {
    let mut apps = installed(xdg);
    if !apps.is_empty() {
        let images: HashSet<_> = apps
            .iter()
            .flat_map(|app| std::iter::once(&app.identifier).chain(&app.aliases))
            .map(|alias| alias.to_ascii_lowercase())
            .collect();
        let processes = crate::proc_fs::matching_process_candidates(
            crate::proc_fs::effective_uid(),
            std::process::id(),
            |pid| {
                fs::read_link(format!("/proc/{pid}/exe"))
                    .ok()
                    .as_deref()
                    .and_then(Path::file_name)
                    .and_then(|exe| exe.to_str())
                    .is_some_and(|exe| {
                        images.contains(&exe.trim_end_matches(" (deleted)").to_ascii_lowercase())
                    })
            },
        );
        match_running(&mut apps, &processes);
    }
    apps
}

// A launcher can be a symlink (e.g. a Flatpak export). Refuse devices, pipes
// and oversized files, including files replaced while the scan is in flight.
fn read(path: &Path) -> Option<String> {
    const LIMIT: u64 = 512 * 1024;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return None;
    }
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= LIMIT).then_some(text)
}

fn category(categories: &str) -> Option<Category> {
    use Category::*;
    let mut media = false;
    for key in categories.split(';') {
        match key {
            "WebBrowser" => return Some(Browser),
            "Email" => return Some(Mail),
            "TextEditor" | "IDE" => return Some(Editor),
            "TerminalEmulator" => return Some(Terminal),
            "Music" | "Audio" => return Some(Music),
            "AudioVideo" => media = true,
            "InstantMessaging" | "Chat" => return Some(Chat),
            "Notes" | "NoteTaking" => return Some(Notes),
            _ => {}
        }
    }
    media.then_some(Music)
}

struct Entry {
    app: Candidate,
    display: bool,
}

fn desktop_entry(path: &Path, id: &str) -> Option<Entry> {
    let section = extract_desktop_entry_section(&read(path)?)?;
    let info = super::desktop_entry_info(&section, id)?;
    if info.name.trim().is_empty() {
        return None;
    }
    let mut app = Candidate::new(info.name, info.desktop_id);
    app.aliases.push(format!("{}.desktop", app.identifier));
    // Name can be localized. Keep the original name for policy matching too.
    if let Some(base) = section.lines().find_map(|s| s.trim().strip_prefix("Name=")) {
        if base != app.name {
            app.alias(base.to_owned());
        }
    }
    for alias in [
        info.exec.exec_basename,
        info.exec.exec_script_basename,
        info.exec.exec_electron_app,
        info.exec.flatpak_id,
        info.startup_wm_class,
    ]
    .into_iter()
    .flatten()
    {
        app.alias(alias);
    }
    // Common launcher scripts start an image with a different basename.
    match app.identifier.as_str() {
        "google-chrome" | "google-chrome-stable" => app.alias("chrome".into()),
        "org.gnome.Terminal" | "gnome-terminal" => app.alias("gnome-terminal-server".into()),
        _ => {}
    }
    if app.category.is_none() {
        app.category = string_key(&section, "Categories").and_then(|s| category(&s));
    }
    if app.category.is_none() {
        let mime = string_key(&section, "MimeType").unwrap_or_default();
        app.category = HANDLERS
            .iter()
            .find(|(_, ty, _)| mime.split(';').any(|s| s == *ty))
            .map(|&(_, _, kind)| kind);
    }
    Some(Entry {
        app,
        display: !bool_key(&section, "NoDisplay"),
    })
}

fn desktop_files(xdg: &Xdg, mut visit: impl FnMut(&Path, String)) {
    let mut seen = HashSet::new();
    let mut remaining = 4096;
    for root in &xdg.applications {
        let mut pending = vec![(root.clone(), 0)];
        while let Some((dir, depth)) = pending.pop() {
            let Ok(files) = fs::read_dir(&dir) else {
                continue;
            };
            for file in files.flatten().take(remaining) {
                remaining -= 1;
                let path = file.path();
                if depth < 3 && file.file_type().is_ok_and(|t| t.is_dir()) {
                    pending.push((path, depth + 1));
                    continue;
                }
                let id = desktop_file_id(root, &path);
                // A higher-priority Hidden=true file masks the same system ID.
                if !id.is_empty() && seen.insert(id.clone()) {
                    visit(&path, id);
                }
            }
        }
    }
}

/// The unexpanded entry behind an exact desktop ID. Unlike a list_apps
/// launch_path, it still says where to put each URL or filename.
#[derive(Debug)]
pub(crate) struct Launcher {
    pub path: PathBuf,
    pub identifier: String,
    pub name: String,
    pub startup_wm_class: Option<String>,
    pub exec: Option<String>,
    pub icon: Option<String>,
    pub directory: Option<String>,
    pub terminal: bool,
}

pub(crate) fn launcher(identifier: &str) -> Option<Launcher> {
    let parse = |path: &Path| {
        let section = extract_desktop_entry_section(&read(path)?)?;
        let info = super::desktop_entry_info(&section, identifier)?;
        if info.name.trim().is_empty() {
            return None;
        }
        Some(Launcher {
            path: path.to_owned(),
            identifier: info.desktop_id,
            name: info.name,
            startup_wm_class: info.startup_wm_class,
            exec: string_key(&section, "Exec"),
            icon: string_key(&section, "Icon"),
            directory: string_key(&section, "Path"),
            terminal: bool_key(&section, "Terminal"),
        })
    };
    let mut launcher = None;
    desktop_files(&Xdg::current(), |path, id| {
        if id == identifier {
            launcher = parse(path);
        }
    });
    launcher
}

fn installed(xdg: &Xdg) -> Vec<Candidate> {
    let mut entries = HashMap::new();
    desktop_files(xdg, |path, id| {
        if let Some(entry) = desktop_entry(path, &id) {
            entries.insert(id, entry);
        }
    });
    let mut chosen = HashSet::new();
    let mut removed = HashSet::new();
    // XDG desktop-specific defaults precede the generic file in each root.
    // mimeinfo.cache advertises support, not an explicit user preference.
    let mime_files = xdg
        .config
        .iter()
        .chain(&xdg.applications)
        .flat_map(|dir| {
            xdg.desktops
                .iter()
                .map(|d| dir.join(format!("{d}-mimeapps.list")))
                .chain([dir.join("mimeapps.list")])
        })
        .chain(xdg.applications.iter().map(|d| d.join("mimeinfo.cache")));
    for path in mime_files {
        let Some(text) = read(&path) else { continue };
        let mut section = "";
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                section = line;
                continue;
            }
            let Some((mime, ids)) = line.split_once('=') else {
                continue;
            };
            let Some(&(_, ty, kind)) = HANDLERS.iter().find(|(_, ty, _)| *ty == mime.trim()) else {
                continue;
            };
            for id in ids
                .split(';')
                .filter_map(|id| id.trim().strip_suffix(".desktop"))
            {
                let Some(entry) = entries.get_mut(id) else {
                    continue;
                };
                let key = (ty, id.to_owned());
                if removed.contains(&key) {
                    continue;
                }
                match section {
                    "[Default Applications]" if chosen.insert(ty) => entry.app.handlers.push(kind),
                    "[Removed Associations]" => {
                        removed.insert(key);
                    }
                    "[MIME Cache]" | "[Added Associations]" => {
                        entry.app.category.get_or_insert(kind);
                    }
                    _ => {}
                }
            }
        }
    }
    entries
        .into_values()
        .filter(|entry| (entry.display && entry.app.relevant()) || !entry.app.handlers.is_empty())
        .map(|entry| entry.app)
        .collect()
}

fn matches_image(app: &Candidate, exe: &str) -> bool {
    app.identifier.eq_ignore_ascii_case(exe)
        || app
            .aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(exe))
}

fn match_running(apps: &mut [Candidate], processes: &[ProcessCandidate]) {
    let regular = processes
        .iter()
        .filter(|p| !is_non_window_helper_process(p))
        .collect::<Vec<_>>();
    for app in apps {
        // Only the original desktop entry can match an image. A process's
        // mutable comm is evidence for exclusions, never another launcher.
        let mut aliases = Vec::new();
        for process in &regular {
            let Some(exe) = process.exe_name.as_deref() else {
                continue;
            };
            if matches_image(app, exe)
                || process
                    .systemd_unit
                    .as_ref()
                    .is_some_and(|unit| unit.app_id == app.identifier)
            {
                app.pids.push(process.pid);
                aliases.push(exe.to_owned());
                aliases.push(process.comm.clone());
                if let Some(unit) = &process.systemd_unit {
                    aliases.push(unit.app_id.clone());
                }
            }
        }
        app.aliases.extend(aliases);
    }
}

#[cfg(test)]
mod tests;
