// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux installed-app enumeration via the XDG Desktop Entry Specification.
//!
//! Scans `.desktop` files in the standard XDG application directories and
//! parses each `[Desktop Entry]` section for `Name`, `Exec`, `NoDisplay`,
//! `Hidden`, and `Type` per
//! <https://specifications.freedesktop.org/desktop-entry-spec/latest/>.

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
pub(crate) mod defaults;

/// Parsed metadata for an installed application's `.desktop` launcher.
#[derive(Debug, Clone)]
pub struct InstalledApp {
    /// Display name from the `Name=` key (best localized variant we can read).
    pub name: String,
    /// The freedesktop "desktop file id" — the `.desktop` file's path
    /// relative to its XDG `applications/` root, with the `.desktop`
    /// suffix stripped and path separators replaced with `-`.
    /// E.g. `org.gnome.Calculator.desktop` → `org.gnome.Calculator`;
    /// `kde4/konqbrowser.desktop` → `kde4-konqbrowser`.
    pub bundle_id: String,
    /// Path the launcher would run — the unexpanded first token of `Exec=`
    /// (field codes like `%U`, `%f` stripped). Pass to `launch_app(launch_path=...)`.
    pub launch_path: String,
    /// RFC3339 timestamp from the `.desktop` file's filesystem mtime, or
    /// `None` if the metadata could not be read.
    pub last_used: Option<String>,
    /// `StartupWMClass=`: the WM_CLASS the entry's windows carry when it
    /// differs from the launcher (`libreoffice --calc` → `libreoffice-calc`).
    pub startup_wm_class: Option<String>,
}

impl InstalledApp {
    /// Whether a top-level window with this WM_CLASS belongs to the app.
    ///
    /// Mirrors the shell's own window-to-app matching: `StartupWMClass`
    /// first, then the desktop file id (`org.gnome.Nautilus`), its last
    /// segment (`Nautilus`), and the launcher basename (`gnome-terminal`).
    pub fn owns_window_class(&self, wm_class: &str) -> bool {
        if wm_class.is_empty() {
            return false;
        }
        let id_stem = self.bundle_id.rsplit('.').next().unwrap_or(&self.bundle_id);
        let exec = self
            .launch_path
            .split_whitespace()
            .next()
            .and_then(|token| token.rsplit('/').next())
            .unwrap_or("");
        self.startup_wm_class
            .as_deref()
            .into_iter()
            .chain([self.bundle_id.as_str(), id_stem, exec])
            .any(|key| !key.is_empty() && key.eq_ignore_ascii_case(wm_class))
    }
}

/// Return every visible application installed on the system.
///
/// Filters out entries with `NoDisplay=true`, `Hidden=true`, or `Type!=Application`.
/// XDG search order: `$XDG_DATA_HOME/applications` (defaults to
/// `~/.local/share/applications`), then each `$XDG_DATA_DIRS` entry's
/// `applications/` subdir (defaults to
/// `/usr/local/share/applications:/usr/share/applications`).
pub fn list_installed_apps() -> Vec<InstalledApp> {
    let mut seen: std::collections::HashMap<String, InstalledApp> =
        std::collections::HashMap::new();
    for root in xdg_application_dirs() {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let id = desktop_file_id(&root, &path);
            if id.is_empty() {
                continue;
            }
            let Some(app) = parse_desktop_file(&path, &id) else {
                continue;
            };
            // Per the spec, user-scope files (XDG_DATA_HOME) override
            // system-scope ones with the same desktop file id.
            // xdg_application_dirs already yields user-scope first, so
            // insert-if-absent gives us the precedence right.
            seen.entry(app.bundle_id.clone()).or_insert(app);
        }
    }
    let mut out: Vec<InstalledApp> = seen.into_values().collect();
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

fn parse_desktop_entry_info(
    path: &Path,
    bundle_id: &str,
) -> Option<crate::foreign_toplevel_pid::DesktopEntryInfo> {
    if bundle_id.is_empty() {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let entry = extract_desktop_entry_section(&text)?;
    desktop_entry_info(&entry, bundle_id)
}

fn desktop_entry_info(
    entry: &str,
    bundle_id: &str,
) -> Option<crate::foreign_toplevel_pid::DesktopEntryInfo> {
    if bool_key(entry, "Hidden") {
        return None;
    }
    let type_ = string_key(entry, "Type").unwrap_or_default();
    if !type_.is_empty() && type_ != "Application" {
        return None;
    }
    let exec = match string_key(entry, "Exec") {
        Some(exec_raw) => crate::foreign_toplevel_pid::parse_desktop_exec(&exec_raw),
        None if bool_key(entry, "DBusActivatable") => {
            crate::foreign_toplevel_pid::ParsedDesktopExec::default()
        }
        None => return None,
    };
    Some(crate::foreign_toplevel_pid::DesktopEntryInfo {
        desktop_id: bundle_id.to_owned(),
        name: string_key(entry, "Name").unwrap_or_default(),
        startup_wm_class: string_key(entry, "StartupWMClass").filter(|c| !c.is_empty()),
        exec,
    })
}

/// Look up XDG `.desktop` entry metadata for `app_ids`, including
/// `NoDisplay=true` entries (which PWAs, demo apps, and helper launchers often
/// set) while still skipping `Hidden=true` and non-`Application` entries.
///
/// Checks exact `<app_id>.desktop` paths first; scans the standard XDG
/// application directories once only when any requested `app_id` was not found
/// directly (for case differences, `StartupWMClass=`, or Flatpak IDs).
pub(crate) fn lookup_desktop_entries_for_app_ids(
    app_ids: &[&str],
) -> Vec<crate::foreign_toplevel_pid::DesktopEntryInfo> {
    let mut wanted: Vec<String> = app_ids
        .iter()
        .map(|id| crate::foreign_toplevel_pid::strip_desktop_suffix(id).to_owned())
        .filter(|id| !id.is_empty())
        .collect();
    wanted.sort();
    wanted.dedup();
    if wanted.is_empty() {
        return Vec::new();
    }

    let dirs = xdg_application_dirs();
    let mut seen: std::collections::HashMap<String, crate::foreign_toplevel_pid::DesktopEntryInfo> =
        std::collections::HashMap::new();
    let mut missing = false;

    for id in &wanted {
        if id.contains('/') || id.contains('\\') || id == "." || id.contains("..") {
            missing = true;
            continue;
        }
        let mut found = false;
        for root in &dirs {
            let candidate = root.join(format!("{id}.desktop"));
            if let Some(info) = parse_desktop_entry_info(&candidate, id) {
                seen.entry(info.desktop_id.clone()).or_insert(info);
                found = true;
                break;
            }
        }
        if !found {
            missing = true;
        }
    }

    if missing {
        for root in &dirs {
            let Ok(entries) = fs::read_dir(root) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                    continue;
                }
                let id = desktop_file_id(root, &path);
                if id.is_empty() || seen.contains_key(&id) {
                    continue;
                }
                let Some(info) = parse_desktop_entry_info(&path, &id) else {
                    continue;
                };
                seen.entry(info.desktop_id.clone()).or_insert(info);
            }
        }
    }

    let mut out: Vec<_> = seen.into_values().collect();
    out.sort_unstable_by(|a, b| a.desktop_id.cmp(&b.desktop_id));
    out
}

/// Build the search-path list per the XDG Base Directory Specification.
fn xdg_application_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let home = std::env::var("HOME").unwrap_or_default();
    let xdg_data_home = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            if home.is_empty() {
                String::new()
            } else {
                format!("{home}/.local/share")
            }
        });
    if !xdg_data_home.is_empty() {
        out.push(PathBuf::from(format!("{xdg_data_home}/applications")));
    }
    let xdg_data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
    for d in xdg_data_dirs.split(':').filter(|s| !s.is_empty()) {
        out.push(PathBuf::from(format!("{d}/applications")));
    }
    out
}

/// Compute the canonical "desktop file id" per the freedesktop Desktop Entry
/// spec: the path of the `.desktop` file relative to its XDG `applications/`
/// root, with the `.desktop` suffix stripped and any path separators replaced
/// with `-`. This is what associations/launchers reference and guarantees
/// uniqueness across nested category dirs (e.g. `category/foo.desktop` →
/// `category-foo`, distinct from a sibling `foo.desktop` → `foo`).
///
/// Returns an empty string when `path` is not under `root` or has no
/// `.desktop` suffix.
fn desktop_file_id(root: &Path, path: &Path) -> String {
    let rel = match path.strip_prefix(root) {
        Ok(r) => r,
        Err(_) => return String::new(),
    };
    let rel_str = match rel.to_str() {
        Some(s) => s,
        None => return String::new(),
    };
    let stem = match rel_str.strip_suffix(".desktop") {
        Some(s) => s,
        None => return String::new(),
    };
    // Use forward slash as the canonical separator (Linux only — `Path`
    // separators are always `/` here, but normalize defensively).
    stem.replace([std::path::MAIN_SEPARATOR, '/'], "-")
}

/// Parse a `.desktop` file. Returns `None` for entries the caller should skip
/// (`NoDisplay=true`, `Hidden=true`, `Type!=Application`, missing `Exec` or `Name`).
///
/// `bundle_id` is the precomputed desktop file id (see `desktop_file_id`).
fn parse_desktop_file(path: &Path, bundle_id: &str) -> Option<InstalledApp> {
    let text = fs::read_to_string(path).ok()?;
    let entry = extract_desktop_entry_section(&text)?;

    if bool_key(&entry, "NoDisplay") || bool_key(&entry, "Hidden") {
        return None;
    }
    let type_ = string_key(&entry, "Type").unwrap_or_default();
    if !type_.is_empty() && type_ != "Application" {
        return None;
    }

    let name = string_key(&entry, "Name")?;
    let exec_raw = string_key(&entry, "Exec")?;
    let launch_path = strip_exec_field_codes(&exec_raw);
    if launch_path.is_empty() {
        return None;
    }

    if bundle_id.is_empty() {
        return None;
    }
    let bundle_id = bundle_id.to_owned();

    let last_used = fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| cua_driver_core::timestamp::unix_secs_to_rfc3339(d.as_secs() as i64));

    Some(InstalledApp {
        name,
        bundle_id,
        launch_path,
        last_used,
        startup_wm_class: string_key(&entry, "StartupWMClass").filter(|class| !class.is_empty()),
    })
}

/// Return the `[Desktop Entry]` section's key/value lines as one blob.
/// We only need a flat string lookup, so a Vec<(String, String)> is overkill —
/// pull the section into a `String` and let `string_key` re-scan it.
fn extract_desktop_entry_section(text: &str) -> Option<String> {
    let mut in_section = false;
    let mut out = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(header) = trimmed.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            in_section = header == "Desktop Entry";
            continue;
        }
        if in_section && !trimmed.is_empty() && !trimmed.starts_with('#') {
            out.push_str(line);
            out.push('\n');
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn string_key(section: &str, key: &str) -> Option<String> {
    // Prefer a localized variant matching $LANG when present (`Key[xx]=...`).
    // Fall back to the bare `Key=...`. We only look at the language root
    // (everything before the first `.` or `_`), so `en_US.UTF-8` matches `en`.
    let lang = std::env::var("LANG").unwrap_or_default();
    let lang_root: String = lang.split(['.', '@']).next().unwrap_or("").to_owned();
    let lang_short: String = lang_root.split('_').next().unwrap_or("").to_owned();

    let candidates = [
        format!("{key}[{lang_root}]="),
        format!("{key}[{lang_short}]="),
        format!("{key}="),
    ];
    for cand in &candidates {
        if cand.starts_with(&format!("{key}[]=")) {
            continue;
        }
        for line in section.lines() {
            if let Some(rest) = line.strip_prefix(cand.as_str()) {
                let value = rest.trim_end_matches('\r').to_owned();
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn bool_key(section: &str, key: &str) -> bool {
    string_key(section, key)
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Strip XDG `Exec=` field codes (`%f`, `%F`, `%u`, `%U`, `%i`, `%c`, `%k`)
/// and return only the program token. We deliberately don't try to honor
/// quoted argv reconstruction — the caller passes the result to
/// `launch_app(launch_path=...)`, which spawns it through `sh -c`.
fn strip_exec_field_codes(exec: &str) -> String {
    let mut out = String::with_capacity(exec.len());
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            // Consume the field-code letter, drop both.
            chars.next();
            continue;
        }
        out.push(c);
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_field_codes() {
        assert_eq!(strip_exec_field_codes("firefox %U"), "firefox");
        assert_eq!(
            strip_exec_field_codes("/usr/bin/gedit %f"),
            "/usr/bin/gedit"
        );
        assert_eq!(strip_exec_field_codes("xterm -e %F"), "xterm -e");
    }

    #[test]
    fn skips_nodisplay_entry() {
        let body = "\
[Desktop Entry]
Type=Application
Name=Hidden Helper
Exec=/usr/libexec/helper
NoDisplay=true
";
        let dir = std::env::temp_dir().join(format!("cua-driver-rs-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("hidden-helper.desktop");
        std::fs::write(&path, body).unwrap();
        assert!(parse_desktop_file(&path, "hidden-helper").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parses_minimal_entry() {
        let body = "\
[Desktop Entry]
Type=Application
Name=Demo App
Exec=/opt/demo/bin/demo %U
";
        let dir = std::env::temp_dir().join(format!("cua-driver-rs-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("demo-app.desktop");
        std::fs::write(&path, body).unwrap();
        let parsed = parse_desktop_file(&path, "demo-app").expect("parses");
        assert_eq!(parsed.name, "Demo App");
        assert_eq!(parsed.launch_path, "/opt/demo/bin/demo");
        assert_eq!(parsed.bundle_id, "demo-app");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn owns_window_class_by_startup_wm_class_id_or_launcher() {
        let entry = |bundle_id: &str, launch_path: &str, wm_class: Option<&str>| InstalledApp {
            name: "x".into(),
            bundle_id: bundle_id.into(),
            launch_path: launch_path.into(),
            last_used: None,
            startup_wm_class: wm_class.map(str::to_owned),
        };
        let calc = entry("libreoffice-calc", "libreoffice", Some("libreoffice-calc"));
        assert!(calc.owns_window_class("libreoffice-calc"));
        assert!(!calc.owns_window_class("libreoffice-writer"));
        assert!(!calc.owns_window_class(""));
        let chrome = entry("google-chrome", "chrome-stable", Some("Google-chrome"));
        assert!(chrome.owns_window_class("google-chrome"));
        let files = entry("org.gnome.Nautilus", "nautilus --new-window", None);
        assert!(files.owns_window_class("Org.gnome.Nautilus"));
        assert!(files.owns_window_class("nautilus"));
        let terminal = entry("org.gnome.Terminal", "gnome-terminal", None);
        assert!(terminal.owns_window_class("Gnome-terminal"));
        assert!(!terminal.owns_window_class("Terminal-server"));
    }

    #[test]
    fn desktop_file_id_flat() {
        let root = Path::new("/usr/share/applications");
        let path = Path::new("/usr/share/applications/firefox.desktop");
        assert_eq!(desktop_file_id(root, path), "firefox");
    }

    #[test]
    fn desktop_file_id_nested_disambiguates() {
        // Two distinct .desktop files that would have collided under the
        // old `file_stem()`-only scheme now get unique ids.
        let root = Path::new("/usr/share/applications");
        let flat = Path::new("/usr/share/applications/foo.desktop");
        let nested = Path::new("/usr/share/applications/category/foo.desktop");
        assert_eq!(desktop_file_id(root, flat), "foo");
        assert_eq!(desktop_file_id(root, nested), "category-foo");
        assert_ne!(
            desktop_file_id(root, flat),
            desktop_file_id(root, nested),
            "nested .desktop entries must not collide with flat ones"
        );
    }

    #[test]
    fn desktop_file_id_returns_empty_outside_root() {
        let root = Path::new("/usr/share/applications");
        let other = Path::new("/opt/something.desktop");
        assert_eq!(desktop_file_id(root, other), "");
    }

    #[test]
    fn dbus_activatable_entry_without_exec_keeps_name_and_wm_class() {
        let dir = std::env::temp_dir().join(format!("cua-driver-rs-dbus-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let dbus_path = dir.join("org.example.DbusApp.desktop");
        std::fs::write(
            &dbus_path,
            "[Desktop Entry]\nType=Application\nName=D-Bus App\nStartupWMClass=dbus-app\nDBusActivatable=true\n",
        )
        .unwrap();
        let parsed =
            parse_desktop_entry_info(&dbus_path, "org.example.DbusApp").expect("should parse");
        assert_eq!(parsed.name, "D-Bus App");
        assert_eq!(parsed.startup_wm_class.as_deref(), Some("dbus-app"));
        assert_eq!(
            parsed.exec,
            crate::foreign_toplevel_pid::ParsedDesktopExec::default()
        );

        let no_exec_path = dir.join("org.example.NoExec.desktop");
        std::fs::write(
            &no_exec_path,
            "[Desktop Entry]\nType=Application\nName=No Exec\n",
        )
        .unwrap();
        assert!(parse_desktop_entry_info(&no_exec_path, "org.example.NoExec").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
