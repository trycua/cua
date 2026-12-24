// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fail-closed PID correlation and capture-ownership verification for generic
//! Wayland foreign toplevels (`ext_foreign_toplevel_list_v1` and
//! `zwlr_foreign_toplevel_manager_v1`).
//!
//! Neither `ext_foreign_toplevel_list_v1` nor `zwlr_foreign_toplevel_manager_v1`
//! (nor `zcosmic_toplevel_info_v1`) exposes the owning client's PID. When an
//! application runs without AT-SPI2 (for example `NO_AT_BRIDGE=1`, or toolkits
//! without an accessibility bridge) or publishes a Wayland `app_id` that does
//! not literally equal its AT-SPI `app_name` (reverse-DNS desktop IDs,
//! Chromium/PWA `chrome-...` IDs, Electron wrappers), an exact-string AT-SPI
//! join leaves `pid = None` and prevents targeting or capturing the toplevel.
//!
//! This module correlates unmatched toplevels strictly and conservatively:
//! 1. Exact AT-SPI title / `app_id` pairing (preserving the existing contract).
//! 2. Globally unique normalized AT-SPI pairing (Chromium/PWA title + brand,
//!    XDG desktop-entry identity, and reverse-DNS `app_id` ↔ executable/name).
//! 3. Globally unique XWayland `(title, app_id)` pairing for hybrid sessions.
//! 4. Globally unique systemd user application unit (`app-*.scope`,
//!    `app-*.service`, `dbus-:*-*.service`, `snap.<pkg>.<app>-<uuid>.scope`)
//!    and `/proc` executable / XDG desktop-entry correlation, strictly scoped
//!    to live, same-UID, non-helper thread-group leaders in the same Wayland
//!    display session.
//!
//! Every tier fails closed on incomplete listings, missing executables
//! (blocking `prctl(PR_SET_NAME)` `comm`-only spoofing), generic interpreters,
//! cross-UID/setuid processes, conflicting `WAYLAND_DISPLAY` sessions, or any
//! ambiguity on either side (multiple matching toplevels or multiple matching
//! processes).
//!
//! Kept free of Wayland, D-Bus, X11, and `/proc` I/O so its unit tests compile
//! and run on every host, not only on Linux.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::wlr_foreign_toplevel::PidOwnership;

/// One foreign toplevel awaiting PID attribution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToplevelInput<'a> {
    pub app_id: &'a str,
    pub title: &'a str,
}

/// One AT-SPI top-level window candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AtspiCandidate<'a> {
    pub pid: Option<u32>,
    pub app_name: &'a str,
    pub title: &'a str,
    /// Executable basename of `pid` (if live, same-UID, and readable), used to
    /// corroborate non-exact `app_id` ↔ AT-SPI pairings.
    pub exe_name: Option<&'a str>,
}

/// One XWayland (X11) top-level window candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct X11Candidate<'a> {
    pub pid: Option<u32>,
    pub app_name: &'a str,
    pub title: &'a str,
}

/// Executable metadata parsed from an XDG desktop entry's `Exec=` line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ParsedDesktopExec {
    /// Normalized absolute executable path when `Exec=` names an absolute path
    /// (e.g. `/usr/bin/cosmic-term`).
    pub exec_path: Option<String>,
    /// Non-interpreter executable basename (e.g. `cosmic-term`, `gimp-2.10`).
    pub exec_basename: Option<String>,
    /// Script basename when `Exec=` invokes an interpreter
    /// (e.g. `python3 /usr/bin/gnome-tweaks` → `gnome-tweaks`).
    pub exec_script_basename: Option<String>,
    /// App name inferred when `Exec=` invokes a shared Electron runtime against
    /// an `.asar` bundle (e.g. `electron31 /usr/lib/obsidian/app.asar`).
    pub exec_electron_app: Option<String>,
    /// Flatpak application ID when `Exec=` uses `flatpak run ... <id>`.
    pub flatpak_id: Option<String>,
}

/// Minimal XDG `.desktop` entry metadata for `app_id` correlation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DesktopEntryInfo {
    /// Desktop file ID without `.desktop` (e.g. `com.system76.CosmicTerm`).
    pub desktop_id: String,
    /// Display `Name=` (used only for AT-SPI `app_name` pairing, never `/proc`).
    pub name: String,
    /// `StartupWMClass=` when present.
    pub startup_wm_class: Option<String>,
    /// Parsed `Exec=` metadata.
    pub exec: ParsedDesktopExec,
}

/// Parsed systemd user application unit from `/proc/<pid>/cgroup`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SystemdAppUnit {
    /// Canonical cgroup path up to the matched unit (distinguishes two
    /// separate instances of the same app, e.g. `app-foo-1.scope` vs
    /// `app-foo-2.scope`).
    pub unit_path: String,
    /// Unescaped application identifier (without trailing `.desktop`).
    pub app_id: String,
    /// Optional alternate alias (for `snap.<pkg>.<app>-<uuid>.scope` when
    /// `pkg == app`, `app_id` is `<pkg>_<app>` and `alias` is `Some(<pkg>)`).
    pub alias: Option<String>,
    /// True for `app-flatpak-<id>-*.scope`.
    pub is_flatpak: bool,
}

/// Verified fields parsed from `/proc/<pid>/status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProcStatusInfo {
    pub ppid: u32,
    pub uid: u32,
    pub comm: String,
}

/// One live, same-UID, thread-group-leader Linux process snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProcessCandidate {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    /// `/proc/<pid>/comm` (trimmed, kernel-truncated to 15 bytes).
    pub comm: String,
    /// Basename of `/proc/<pid>/exe` (with ` (deleted)` stripped), if readable.
    pub exe_name: Option<String>,
    /// Full path of `/proc/<pid>/exe` (with ` (deleted)` stripped), if readable.
    pub exe_path: Option<String>,
    /// Raw `/proc/<pid>/cmdline` bytes (NUL-separated, or space-joined after
    /// `setproctitle`).
    pub cmdline: Vec<u8>,
    /// Whether this process is Chromium- or Electron-based (including packaged
    /// Electron layouts discovered on disk).
    pub is_chromium_or_electron: bool,
    /// Parsed systemd user app unit from `/proc/<pid>/cgroup`, if any.
    pub systemd_unit: Option<SystemdAppUnit>,
}

/// Display-session metadata lazily read from `/proc/<pid>/environ` only for
/// candidate PIDs that matched a toplevel.
///
/// Flatpak membership is intentionally omitted here because `FLATPAK_ID` and
/// `container=flatpak` in `/proc/<pid>/environ` are process-controlled and
/// spoofable; Flatpak handling is gated strictly on the verified systemd cgroup
/// (`SystemdAppUnit::is_flatpak`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProcessEnvHint {
    pub wayland_display: Option<String>,
    pub display: Option<String>,
    pub has_wayland_socket: bool,
    /// Desktop ID from `GIO_LAUNCHED_DESKTOP_FILE` only when
    /// `GIO_LAUNCHED_DESKTOP_FILE_PID == pid`.
    pub gio_desktop_id: Option<String>,
}

/// The driver's own display session and identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionContext<'a> {
    pub self_pid: u32,
    pub effective_uid: u32,
    pub wayland_display: Option<&'a str>,
    pub display: Option<&'a str>,
    /// Whether another numbered `wayland-*` socket exists alongside a
    /// non-default `wayland_display` (for example an outer `wayland-0`
    /// compositor alongside a nested `wayland-1` session).
    pub has_other_wayland_session: bool,
}

/// Outcome of attributing one foreign toplevel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToplevelMatch {
    /// Matched an AT-SPI window by index (caller copies PID + geometry and
    /// marks that AT-SPI window claimed).
    Atspi(usize),
    /// Matched a live same-UID process PID (via XWayland, systemd cgroup
    /// unit, or `/proc` executable/desktop-entry correlation). Geometry stays
    /// unknown (`0x0`).
    Pid(u32),
}

/// Result of Step 1 (exact AT-SPI pairing), allowing callers to skip reading
/// `/proc`, `.desktop`, and X11 when every toplevel is already attributed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExactAtspiResult {
    pub matched: Vec<Option<ToplevelMatch>>,
    pub claimed_atspi: Vec<bool>,
}

/// Browser family used for Chromium/PWA correlation without cross-matching
/// distinct browsers (for example Brave vs Chromium).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ChromiumBrand {
    GoogleChrome,
    Chromium,
    /// Generic `chrome-...` (Chromium and Chrome both emit `chrome-<id>-...`
    /// for `--app=` / installed PWAs) or an unbranded `chrome` binary.
    ChromeOrChromium,
    Brave,
    Edge,
    Vivaldi,
    Opera,
}

impl ChromiumBrand {
    fn compatible(self, other: Self) -> bool {
        self == other
            || (matches!(
                self,
                Self::GoogleChrome | Self::Chromium | Self::ChromeOrChromium
            ) && matches!(
                other,
                Self::GoogleChrome | Self::Chromium | Self::ChromeOrChromium
            ) && (self == Self::ChromeOrChromium || other == Self::ChromeOrChromium))
    }

    fn shares_family(self, other: Self) -> bool {
        self == other
            || (matches!(
                self,
                Self::GoogleChrome | Self::Chromium | Self::ChromeOrChromium
            ) && matches!(
                other,
                Self::GoogleChrome | Self::Chromium | Self::ChromeOrChromium
            ))
    }
}

/// Strip a trailing `.desktop` suffix (ASCII case-insensitive) and whitespace.
pub(crate) fn strip_desktop_suffix(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.len() > 8 && trimmed[trimmed.len() - 8..].eq_ignore_ascii_case(".desktop") {
        &trimmed[..trimmed.len() - 8]
    } else {
        trimmed
    }
}

/// Normalize an executable basename: strip trailing ` (deleted)` and NixOS's
/// `.name-wrapped` wrapper convention.
pub(crate) fn normalize_exe_name(name: &str) -> &str {
    let trimmed = name.trim().trim_end_matches(" (deleted)").trim();
    if let Some(inner) = trimmed
        .strip_prefix('.')
        .and_then(|s| s.strip_suffix("-wrapped"))
    {
        if !inner.is_empty() {
            return inner;
        }
    }
    trimmed
}

/// Parse `/proc/<pid>/status` and accept only a live thread-group leader whose
/// real and effective UIDs both equal `expected_uid` (rejecting zombies, dead
/// tasks, secondary threads, kernel threads, other users, and setuid binaries).
pub(crate) fn parse_proc_status(
    pid: u32,
    status: &str,
    expected_uid: u32,
) -> Option<ProcStatusInfo> {
    if pid <= 1 {
        return None;
    }
    let mut name = String::new();
    let mut state_ok = false;
    let mut tgid = None;
    let mut ppid = 0u32;
    let mut uids = None;
    let mut is_kthread = false;

    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Name:") {
            name = rest.trim().to_owned();
        } else if let Some(rest) = line.strip_prefix("State:") {
            state_ok = rest
                .trim()
                .chars()
                .next()
                .is_some_and(|ch| !matches!(ch, 'Z' | 'X'));
        } else if let Some(rest) = line.strip_prefix("Tgid:") {
            tgid = rest.trim().parse::<u32>().ok();
        } else if let Some(rest) = line.strip_prefix("PPid:") {
            ppid = rest.trim().parse::<u32>().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("Uid:") {
            let mut parts = rest.split_whitespace();
            let ruid = parts.next().and_then(|v| v.parse::<u32>().ok());
            let euid = parts.next().and_then(|v| v.parse::<u32>().ok());
            if let (Some(r), Some(e)) = (ruid, euid) {
                uids = Some((r, e));
            }
        } else if let Some(rest) = line.strip_prefix("Kthread:") {
            is_kthread = rest.trim() == "1";
        }
    }

    if is_kthread || !state_ok || tgid != Some(pid) {
        return None;
    }
    let (ruid, euid) = uids?;
    if ruid != expected_uid || euid != expected_uid {
        return None;
    }
    Some(ProcStatusInfo {
        ppid,
        uid: euid,
        comm: name,
    })
}

/// Unescape systemd unit-name `\xNN` byte escapes, rejecting NUL or invalid
/// UTF-8.
fn unescape_systemd_unit(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1] == b'x' {
            let hi = (bytes[i + 2] as char).to_digit(16)?;
            let lo = (bytes[i + 3] as char).to_digit(16)?;
            let val = ((hi << 4) | lo) as u8;
            if val == 0 {
                return None;
            }
            out.push(val);
            i += 4;
        } else {
            if bytes[i] == 0 {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.is_empty() || decoded.contains('/') || decoded.chars().any(char::is_control) {
        return None;
    }
    Some(decoded)
}

fn is_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn strip_trailing_uuid(s: &str) -> Option<&str> {
    if s.len() <= 37 {
        return None;
    }
    let split = s.len() - 37;
    let sep = s.as_bytes()[split];
    if (sep == b'-' || sep == b'.') && is_uuid(&s[split + 1..]) {
        Some(&s[..split])
    } else {
        None
    }
}

fn is_known_systemd_launcher(segment: &str) -> bool {
    matches!(
        segment.to_ascii_lowercase().as_str(),
        "gnome"
            | "kde"
            | "cosmic"
            | "flatpak"
            | "glib"
            | "dbus"
            | "xdg"
            | "systemd"
            | "xfce"
            | "mate"
            | "cinnamon"
            | "lxqt"
            | "lxde"
            | "sway"
            | "hyprland"
            | "niri"
            | "fuzzel"
            | "rofi"
            | "wofi"
            | "walker"
            | "autostart"
            | "desktop"
            | "uwsm"
            | "app2unit"
            | "pop"
            | "pantheon"
            | "budgie"
    )
}

fn is_random_unit_suffix(segment: &str) -> bool {
    !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_hexdigit())
}

fn looks_like_reverse_dns_id(segment: &str) -> bool {
    let mut parts = segment.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    let rest: Vec<&str> = parts.collect();
    !rest.is_empty()
        && first.len() >= 2
        && first.bytes().all(|b| b.is_ascii_alphabetic())
        && rest
            .iter()
            .all(|part| !part.is_empty() && part.bytes().any(|b| b.is_ascii_alphabetic()))
}

fn parse_app_unit_body(body: &str, has_random_suffix: bool) -> Option<(Option<&str>, String)> {
    let (body, has_random) = if has_random_suffix {
        match strip_trailing_uuid(body) {
            Some(stripped) => (stripped, false),
            None => (body, true),
        }
    } else {
        (body, false)
    };

    let segments: Vec<&str> = body.split('-').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return None;
    }

    let core = if has_random
        && segments.len() >= 2
        && segments.last().copied().is_some_and(is_random_unit_suffix)
    {
        &segments[..segments.len() - 1]
    } else {
        &segments[..]
    };

    match core {
        [] => None,
        [single] => Some((None, unescape_systemd_unit(single)?)),
        [first, second] => {
            if is_known_systemd_launcher(first) {
                return Some((Some(first), unescape_systemd_unit(second)?));
            }
            if second.contains('.') {
                let decoded = unescape_systemd_unit(second)?;
                if looks_like_reverse_dns_id(&decoded) {
                    return Some((Some(first), decoded));
                }
            }
            Some((None, unescape_systemd_unit(&core.join("-"))?))
        }
        [first, rest @ ..] if is_known_systemd_launcher(first) && !rest.is_empty() => {
            Some((Some(first), unescape_systemd_unit(&rest.join("-"))?))
        }
        many => Some((None, unescape_systemd_unit(&many.join("-"))?)),
    }
}

/// Parse a systemd desktop application unit from `/proc/<pid>/cgroup`.
///
/// Only accepts units under `user-<expected_uid>.slice` or
/// `user@<expected_uid>.service` so system services and other users' scopes
/// are ignored.
pub(crate) fn parse_systemd_app_unit(cgroup: &str, expected_uid: u32) -> Option<SystemdAppUnit> {
    let mut v1_path = None;
    let mut v2_path = None;
    for line in cgroup.lines() {
        let line = line.trim_end_matches('\r');
        let mut parts = line.splitn(3, ':');
        let (Some(hierarchy), Some(controllers), Some(path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if !path.starts_with('/') {
            continue;
        }
        if hierarchy == "0" && controllers.is_empty() {
            v2_path = Some(path);
            break;
        }
        if controllers.split(',').any(|c| c == "name=systemd") {
            v1_path = Some(path);
        }
    }
    let path = v2_path.or(v1_path)?;
    let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    let user_slice = format!("user-{expected_uid}.slice");
    let user_service = format!("user@{expected_uid}.service");
    let user_root_idx = components
        .iter()
        .rposition(|&c| c == user_service)
        .or_else(|| components.iter().rposition(|&c| c == user_slice))?;

    for idx in (user_root_idx + 1..components.len()).rev() {
        let unit = components[idx];
        let unit_path = || format!("/{}", components[..=idx].join("/"));

        if let Some(rest) = unit
            .strip_prefix("snap.")
            .and_then(|s| s.strip_suffix(".scope"))
        {
            let stripped = strip_trailing_uuid(rest).unwrap_or(rest);
            let Some((pkg, app)) = stripped.split_once('.') else {
                continue;
            };
            if pkg.is_empty() || app.is_empty() || app.contains('/') {
                continue;
            }
            let app_id = format!("{pkg}_{app}");
            let alias = (pkg == app).then(|| pkg.to_owned());
            return Some(SystemdAppUnit {
                unit_path: unit_path(),
                app_id,
                alias,
                is_flatpak: false,
            });
        }

        if let Some(body) = unit
            .strip_prefix("app-")
            .and_then(|s| s.strip_suffix(".scope"))
        {
            let Some((launcher, raw_id)) = parse_app_unit_body(body, true) else {
                continue;
            };
            let app_id = strip_desktop_suffix(&raw_id).to_owned();
            if app_id.is_empty() {
                continue;
            }
            let is_flatpak = launcher.is_some_and(|l| l.eq_ignore_ascii_case("flatpak"));
            return Some(SystemdAppUnit {
                unit_path: unit_path(),
                app_id,
                alias: None,
                is_flatpak,
            });
        }

        if let Some(body) = unit
            .strip_prefix("app-")
            .and_then(|s| s.strip_suffix(".service"))
        {
            let base = body.split_once('@').map_or(body, |(before, _)| before);
            let Some((launcher, raw_id)) = parse_app_unit_body(base, false) else {
                continue;
            };
            let app_id = strip_desktop_suffix(&raw_id).to_owned();
            if app_id.is_empty() {
                continue;
            }
            let is_flatpak = launcher.is_some_and(|l| l.eq_ignore_ascii_case("flatpak"));
            return Some(SystemdAppUnit {
                unit_path: unit_path(),
                app_id,
                alias: None,
                is_flatpak,
            });
        }

        if let Some(body) = unit
            .strip_prefix("dbus-")
            .and_then(|s| s.strip_suffix(".service"))
        {
            let base = body.split_once('@').map_or(body, |(before, _)| before);
            let Some((bus, name)) = base.split_once('-') else {
                continue;
            };
            if !bus.starts_with(':') || name.is_empty() {
                continue;
            }
            let Some(raw_id) = unescape_systemd_unit(name) else {
                continue;
            };
            let app_id = strip_desktop_suffix(&raw_id).to_owned();
            if app_id.is_empty() {
                continue;
            }
            return Some(SystemdAppUnit {
                unit_path: unit_path(),
                app_id,
                alias: None,
                is_flatpak: false,
            });
        }
    }
    None
}

/// Parse display-session and launcher metadata from raw `/proc/<pid>/environ`
/// bytes. `GIO_LAUNCHED_DESKTOP_FILE` is accepted only when
/// `GIO_LAUNCHED_DESKTOP_FILE_PID` equals `pid` so child processes spawned by
/// a launched app (e.g. from a terminal) never inherit its desktop file.
pub(crate) fn parse_environ_hint(raw: &[u8], pid: u32) -> ProcessEnvHint {
    let mut hint = ProcessEnvHint::default();
    let mut gio_file: Option<String> = None;
    let mut gio_pid: Option<u32> = None;

    for entry in raw.split(|&b| b == 0) {
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = &entry[..eq];
        let val = &entry[eq + 1..];
        let non_empty_str = || {
            std::str::from_utf8(val)
                .ok()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        match key {
            b"WAYLAND_DISPLAY" => hint.wayland_display = non_empty_str(),
            b"DISPLAY" => hint.display = non_empty_str(),
            b"WAYLAND_SOCKET" => hint.has_wayland_socket = !val.is_empty(),
            // Intentionally ignore `FLATPAK_ID` and `container=flatpak`: any
            // process can set them; Flatpak status comes only from its cgroup.
            b"GIO_LAUNCHED_DESKTOP_FILE" => gio_file = non_empty_str(),
            b"GIO_LAUNCHED_DESKTOP_FILE_PID" => {
                gio_pid = std::str::from_utf8(val)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok());
            }
            _ => {}
        }
    }

    if gio_pid == Some(pid) {
        if let Some(file) = gio_file {
            let base = file.rsplit('/').next().unwrap_or(&file);
            let id = strip_desktop_suffix(base);
            if !id.is_empty() {
                hint.gio_desktop_id = Some(id.to_owned());
            }
        }
    }
    hint
}

fn split_desktop_exec_tokens(exec_raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = exec_raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some('"') if ch == '\\' => {
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '\\' => {
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
        .into_iter()
        .filter(|tok| {
            !(tok.starts_with('%') && tok.len() == 2)
                && tok != "@@"
                && tok != "@@u"
                && tok != "@@U"
                && tok != "@@f"
                && tok != "@@F"
        })
        .collect()
}

fn is_field_code_or_empty(tok: &str) -> bool {
    tok.is_empty() || (tok.starts_with('%') && tok.len() == 2)
}

fn is_shell(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "sh" | "bash"
            | "dash"
            | "zsh"
            | "fish"
            | "ksh"
            | "mksh"
            | "tcsh"
            | "csh"
            | "ash"
            | "nu"
            | "login"
            | "tmux"
            | "screen"
    )
}

fn is_python(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "python"
        || lower.strip_prefix("python").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b'.' || b == b't')
        })
}

fn is_electron_runtime(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "electron"
        || lower
            .strip_prefix("electron")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn is_script_interpreter(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    is_python(&lower)
        || matches!(
            lower.as_str(),
            "node"
                | "nodejs"
                | "deno"
                | "bun"
                | "ruby"
                | "perl"
                | "php"
                | "lua"
                | "gjs"
                | "gjs-console"
                | "wish"
                | "tclsh"
        )
}

fn is_shell_or_interpreter(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    is_shell(&lower)
        || is_script_interpreter(&lower)
        || is_electron_runtime(&lower)
        || matches!(
            lower.as_str(),
            "env" | "java" | "javaw" | "dotnet" | "mono" | "flatpak" | "snap" | "xdg-open"
        )
}

fn electron_app_from_arg(arg: &str) -> Option<String> {
    let path_str = arg.strip_prefix("--app=").unwrap_or(arg);
    if path_str.is_empty() || path_str.starts_with('-') {
        return None;
    }
    let path = Path::new(path_str);
    let file_name = path.file_name()?.to_str()?;
    let candidate = if file_name.eq_ignore_ascii_case("app.asar")
        || file_name.eq_ignore_ascii_case("default_app.asar")
        || file_name.eq_ignore_ascii_case("package.json")
    {
        let parent = path.parent()?;
        let parent_name = parent.file_name()?.to_str()?;
        if parent_name.eq_ignore_ascii_case("resources") || parent_name.eq_ignore_ascii_case("app")
        {
            let grand = parent.parent()?.file_name()?.to_str()?;
            if grand.eq_ignore_ascii_case("resources") {
                parent.parent()?.parent()?.file_name()?.to_str()?
            } else {
                grand
            }
        } else {
            parent_name
        }
    } else if let Some(stem) = file_name.strip_suffix(".asar") {
        stem
    } else if arg.starts_with("--app=") {
        file_name
    } else if file_name.eq_ignore_ascii_case("resources") {
        path.parent()?.file_name()?.to_str()?
    } else {
        return None;
    };
    let trimmed = candidate.trim();
    if trimmed.is_empty() || matches!(trimmed, "usr" | "lib" | "share" | "opt" | "app") {
        return None;
    }
    Some(trimmed.to_owned())
}

fn script_basename_from_args<'a>(args: &[&'a str], interpreter: &str) -> Option<&'a str> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if is_field_code_or_empty(arg) {
            i += 1;
            continue;
        }
        if arg == "--" {
            i += 1;
            let next = *args.get(i)?;
            return (!is_field_code_or_empty(next))
                .then(|| next.rsplit('/').next().unwrap_or(next));
        }
        if arg.starts_with('-') {
            // Inline code or module execution names no script file.
            if (is_python(interpreter) && matches!(arg, "-c" | "-m"))
                || (is_shell(interpreter) && arg == "-c")
                || matches!(arg, "-e" | "--eval")
            {
                return None;
            }
            // Common flags that take a separate value argument.
            if matches!(
                arg,
                "-W" | "-X" | "-I" | "-r" | "--require" | "--include-path"
            ) {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        let base = arg.rsplit('/').next().unwrap_or(arg);
        return (!base.is_empty()).then_some(base);
    }
    None
}

fn normalize_abs_path(raw: &str) -> Option<String> {
    use std::path::Component;
    let trimmed = raw.trim().trim_end_matches(" (deleted)").trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(seg) => {
                let s = seg.to_str()?;
                if !s.is_empty() {
                    parts.push(s);
                }
            }
            Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!("/{}", parts.join("/")))
}

/// Parse an XDG desktop entry `Exec=` string into normalized matching metadata.
pub(crate) fn parse_desktop_exec(exec_raw: &str) -> ParsedDesktopExec {
    let tokens = split_desktop_exec_tokens(exec_raw);
    let mut i = 0;

    // Skip leading `env [FLAGS] [KEY=VAL ...]`.
    while i < tokens.len() {
        let base = tokens[i].rsplit('/').next().unwrap_or(&tokens[i]);
        if base == "env" {
            i += 1;
            while i < tokens.len() {
                let t = &tokens[i];
                if matches!(t.as_str(), "-u" | "--unset" | "-C" | "--chdir" | "-S") {
                    i += 2;
                    continue;
                }
                if t.starts_with('-') || t.contains('=') {
                    i += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        if tokens[i].contains('=') && !tokens[i].starts_with('/') {
            i += 1;
            continue;
        }
        break;
    }

    let Some(program) = tokens.get(i) else {
        return ParsedDesktopExec::default();
    };
    let prog_base = normalize_exe_name(program.rsplit('/').next().unwrap_or(program));
    let rest: Vec<&str> = tokens[i + 1..].iter().map(String::as_str).collect();

    if prog_base == "flatpak" && rest.first().copied() == Some("run") {
        let mut out = ParsedDesktopExec::default();
        let mut j = 1;
        while j < rest.len() {
            let tok = rest[j];
            if let Some(cmd) = tok.strip_prefix("--command=") {
                let cmd_base = normalize_exe_name(cmd.rsplit('/').next().unwrap_or(cmd));
                if !cmd_base.is_empty() && !is_shell_or_interpreter(cmd_base) {
                    out.exec_path = normalize_abs_path(cmd);
                    out.exec_basename = Some(cmd_base.to_owned());
                }
                j += 1;
            } else if tok == "--command" {
                if let Some(&cmd) = rest.get(j + 1) {
                    let cmd_base = normalize_exe_name(cmd.rsplit('/').next().unwrap_or(cmd));
                    if !cmd_base.is_empty() && !is_shell_or_interpreter(cmd_base) {
                        out.exec_path = normalize_abs_path(cmd);
                        out.exec_basename = Some(cmd_base.to_owned());
                    }
                }
                j += 2;
            } else if tok.starts_with('-') {
                j += 1;
            } else {
                out.flatpak_id = Some(tok.to_owned());
                break;
            }
        }
        return out;
    }

    if prog_base == "snap" && rest.first().copied() == Some("run") {
        let mut out = ParsedDesktopExec::default();
        if let Some(&app) = rest[1..].iter().find(|tok| !tok.starts_with('-')) {
            let app_base = app.split('.').next_back().unwrap_or(app);
            if !app_base.is_empty() && !is_shell_or_interpreter(app_base) {
                out.exec_basename = Some(app_base.to_owned());
            }
        }
        return out;
    }

    if is_electron_runtime(prog_base) {
        let electron_app = rest.iter().find_map(|arg| electron_app_from_arg(arg));
        return ParsedDesktopExec {
            exec_electron_app: electron_app,
            ..Default::default()
        };
    }

    if is_script_interpreter(prog_base) {
        return ParsedDesktopExec {
            exec_script_basename: script_basename_from_args(&rest, prog_base).map(str::to_owned),
            ..Default::default()
        };
    }

    if is_shell_or_interpreter(prog_base) || prog_base.is_empty() {
        return ParsedDesktopExec::default();
    }

    ParsedDesktopExec {
        exec_path: normalize_abs_path(program),
        exec_basename: Some(prog_base.to_owned()),
        ..Default::default()
    }
}

fn cmdline_has_chromium_subprocess_type(raw: &[u8], known_chromium_or_electron: bool) -> bool {
    if crate::at_point_policy::cmdline_is_chromium_helper(raw) {
        return true;
    }
    let text = String::from_utf8_lossy(raw);
    let mut has_any_type = false;
    let mut has_specific_type = false;
    let mut has_chromium_marker = known_chromium_or_electron;
    for tok in text.split(|ch: char| ch == '\0' || ch.is_whitespace()) {
        if let Some(kind) = tok.strip_prefix("--type=") {
            if !kind.is_empty() {
                has_any_type = true;
                if matches!(
                    kind,
                    "renderer"
                        | "zygote"
                        | "gpu-process"
                        | "crashpad-handler"
                        | "ppapi"
                        | "ppapi-broker"
                        | "nacl-loader"
                        | "nacl-broker"
                ) {
                    has_specific_type = true;
                }
            }
        } else if tok.starts_with("--utility-sub-type=")
            || tok.starts_with("--service-sandbox-type=")
            || tok.starts_with("--crashpad-handler-pid=")
            || tok.starts_with("--field-trial-handle=")
            || tok == "--shared-files"
            || tok == "--enable-crash-reporter"
        {
            has_chromium_marker = true;
        }
    }
    has_specific_type || (has_any_type && has_chromium_marker)
}

fn cmdline_has_token(raw: &[u8], needle: &str) -> bool {
    String::from_utf8_lossy(raw)
        .split(|ch: char| ch == '\0' || ch.is_whitespace())
        .any(|tok| tok == needle)
}

/// Whether `proc` is a sandbox wrapper, browser child helper, or session
/// daemon that cannot be the owning GUI application PID of a toplevel window.
pub(crate) fn is_non_window_helper_process(proc: &ProcessCandidate) -> bool {
    let exe_norm = proc.exe_name.as_deref().map(normalize_exe_name);
    let comm_trim = proc.comm.trim();
    let names = [exe_norm, (!comm_trim.is_empty()).then_some(comm_trim)];

    let is_chromium = proc.is_chromium_or_electron
        || exe_norm.is_some_and(crate::walk_timeout::is_chromium)
        || crate::walk_timeout::is_chromium(comm_trim);
    if cmdline_has_chromium_subprocess_type(&proc.cmdline, is_chromium) {
        return true;
    }
    if cmdline_has_token(&proc.cmdline, "-contentproc") {
        return true;
    }
    for name in names.into_iter().flatten() {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "chrome_crashpad_handler"
                | "chrome-sandbox"
                | "crashpad_handler"
                | "nacl_helper"
                | "nacl_helper_bootstrap"
                | "crashhelper"
                | "minidump-analyzer"
                | "plugin-container"
                | "qtwebengineprocess"
                | "bwrap"
                | "srt-bwrap"
                | "flatpak"
                | "flatpak-session-helper"
                | "flatpak-portal"
                | "pressure-vessel-wrap"
                | "xdg-dbus-proxy"
                | "snap-confine"
                | "snap-exec"
                | "at-spi-bus-launcher"
                | "at-spi2-registryd"
                | "dconf-service"
                | "gvfsd"
                | "gvfsd-metadata"
                | "xdg-desktop-portal"
                | "xdg-desktop-portal-gtk"
                | "xdg-desktop-portal-cosmic"
                | "xdg-desktop-portal-wlr"
                | "xdg-desktop-portal-gnome"
                | "xdg-desktop-portal-kde"
                | "dbus-daemon"
                | "dbus-broker"
        ) || name.starts_with("WebKitWebProcess")
            || name.starts_with("WebKitNetworkProcess")
            || name.starts_with("WebKitGPUProcess")
            || name.starts_with("WebKitPluginProcess")
        {
            return true;
        }
    }
    false
}

fn is_chromium_pwa_id(app_id: &str) -> bool {
    let lower = app_id.to_ascii_lowercase();
    if lower.len() > 4 && lower.starts_with("crx_") {
        return true;
    }
    let Some((prefix, rest)) = lower.split_once('-') else {
        return false;
    };
    if !matches!(
        prefix,
        "chrome" | "chromium" | "brave" | "msedge" | "vivaldi" | "opera"
    ) || rest.is_empty()
    {
        return false;
    }
    // Classic 32-letter (`a`-`p`) extension/web-app ID, or Chromium `--app=`
    // URL form (`chrome-example.com__path-Default`).
    rest.split('-')
        .any(|tok| tok.len() == 32 && tok.bytes().all(|b| (b'a'..=b'p').contains(&b)))
        || rest.contains("__")
}

fn chromium_brand_from_app_id(canonical_id: &str) -> Option<ChromiumBrand> {
    if matches!(
        canonical_id,
        "google-chrome"
            | "google-chrome-stable"
            | "google-chrome-beta"
            | "google-chrome-unstable"
            | "com.google.chrome"
            | "com.google.chrome.dev"
            | "com.google.chrome.beta"
            | "com.google.chrome.canary"
    ) {
        return Some(ChromiumBrand::GoogleChrome);
    }
    if matches!(
        canonical_id,
        "chromium"
            | "chromium-browser"
            | "chromium-freeworld"
            | "org.chromium.chromium"
            | "chromium_chromium"
    ) || (canonical_id.starts_with("chromium-") && is_chromium_pwa_id(canonical_id))
    {
        return Some(ChromiumBrand::Chromium);
    }
    if matches!(
        canonical_id,
        "chrome"
            | "chrome-stable"
            | "chrome-beta"
            | "chrome-dev"
            | "chrome-unstable"
            | "chrome-canary"
    ) || ((canonical_id.starts_with("chrome-") || canonical_id.starts_with("crx_"))
        && is_chromium_pwa_id(canonical_id))
    {
        return Some(ChromiumBrand::ChromeOrChromium);
    }
    if matches!(
        canonical_id,
        "brave"
            | "brave-browser"
            | "brave-browser-stable"
            | "brave-browser-beta"
            | "brave-browser-nightly"
            | "com.brave.browser"
    ) || (canonical_id.starts_with("brave-") && is_chromium_pwa_id(canonical_id))
    {
        return Some(ChromiumBrand::Brave);
    }
    if matches!(
        canonical_id,
        "msedge"
            | "microsoft-edge"
            | "microsoft-edge-stable"
            | "microsoft-edge-beta"
            | "microsoft-edge-dev"
            | "com.microsoft.edge"
            | "com.microsoft.edge.dev"
    ) || (canonical_id.starts_with("msedge-") && is_chromium_pwa_id(canonical_id))
    {
        return Some(ChromiumBrand::Edge);
    }
    if matches!(
        canonical_id,
        "vivaldi" | "vivaldi-stable" | "vivaldi-snapshot" | "com.vivaldi.vivaldi"
    ) || (canonical_id.starts_with("vivaldi-") && is_chromium_pwa_id(canonical_id))
    {
        return Some(ChromiumBrand::Vivaldi);
    }
    if matches!(
        canonical_id,
        "opera" | "opera-stable" | "opera-beta" | "opera-developer"
    ) || (canonical_id.starts_with("opera-") && is_chromium_pwa_id(canonical_id))
    {
        return Some(ChromiumBrand::Opera);
    }
    None
}

fn chromium_brand_from_process(
    exe_name: Option<&str>,
    exe_path: Option<&str>,
) -> Option<ChromiumBrand> {
    let exe = exe_name.map(|n| normalize_exe_name(n).to_ascii_lowercase());
    let path_lower = exe_path.map(str::to_ascii_lowercase);
    if let Some(ref p) = path_lower {
        if p.contains("/google/chrome") {
            return Some(ChromiumBrand::GoogleChrome);
        }
        if p.contains("/brave.com/brave") || p.contains("/brave-browser") {
            return Some(ChromiumBrand::Brave);
        }
        if p.contains("/microsoft/msedge") || p.contains("/microsoft-edge") {
            return Some(ChromiumBrand::Edge);
        }
        if p.contains("/vivaldi") {
            return Some(ChromiumBrand::Vivaldi);
        }
        if p.contains("/opera") {
            return Some(ChromiumBrand::Opera);
        }
        if p.contains("/chromium") {
            return Some(ChromiumBrand::Chromium);
        }
    }
    match exe.as_deref()? {
        "google-chrome"
        | "google-chrome-stable"
        | "google-chrome-beta"
        | "google-chrome-unstable" => Some(ChromiumBrand::GoogleChrome),
        "chromium" | "chromium-browser" | "chromium-freeworld" | "chromium-bin" => {
            Some(ChromiumBrand::Chromium)
        }
        "chrome" => Some(ChromiumBrand::ChromeOrChromium),
        "brave" | "brave-browser" => Some(ChromiumBrand::Brave),
        "msedge" | "microsoft-edge" => Some(ChromiumBrand::Edge),
        "vivaldi" | "vivaldi-bin" => Some(ChromiumBrand::Vivaldi),
        "opera" => Some(ChromiumBrand::Opera),
        _ => None,
    }
}

fn chromium_brand_from_atspi(app_name: &str, exe_name: Option<&str>) -> Option<ChromiumBrand> {
    if let Some(brand) = chromium_brand_from_process(exe_name, None) {
        return Some(brand);
    }
    let lower = app_name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "google chrome" | "google-chrome" => Some(ChromiumBrand::GoogleChrome),
        "chromium" | "chromium-browser" | "chromium web browser" => Some(ChromiumBrand::Chromium),
        "chrome" => Some(ChromiumBrand::ChromeOrChromium),
        "brave" | "brave browser" | "brave-browser" => Some(ChromiumBrand::Brave),
        "microsoft edge" | "microsoft-edge" | "msedge" => Some(ChromiumBrand::Edge),
        "vivaldi" | "vivaldi-stable" => Some(ChromiumBrand::Vivaldi),
        "opera" => Some(ChromiumBrand::Opera),
        _ => None,
    }
}

fn camel_to_kebab(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 4);
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_ascii_uppercase() {
            let prev = i.checked_sub(1).map(|p| chars[p]);
            let next = chars.get(i + 1).copied();
            let boundary_from_prev =
                prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit());
            let boundary_to_next = prev.is_some_and(|p| p.is_ascii_uppercase())
                && next.is_some_and(|n| n.is_ascii_lowercase());
            if (boundary_from_prev || boundary_to_next) && !out.ends_with('-') {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch == '_' {
            out.push('-');
        } else {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

fn is_generic_segment(seg_lower: &str) -> bool {
    seg_lower.len() < 3
        || is_shell_or_interpreter(seg_lower)
        || matches!(
            seg_lower,
            "app"
                | "application"
                | "main"
                | "bin"
                | "client"
                | "window"
                | "gui"
                | "desktop"
                | "test"
                | "demo"
                | "service"
                | "helper"
                | "daemon"
                | "viewer"
                | "editor"
                | "browser"
                | "terminal"
                | "player"
                | "manager"
                | "settings"
                | "launcher"
                | "panel"
                | "shell"
                | "core"
                | "start"
                | "run"
        )
}

fn strip_bin_suffix(name: &str) -> &str {
    name.strip_suffix("-bin")
        .or_else(|| name.strip_suffix("_bin"))
        .unwrap_or(name)
}

fn is_libreoffice_key(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "libreoffice"
        || lower.starts_with("libreoffice-")
        || lower == "org.libreoffice.libreoffice"
        || matches!(
            lower.as_str(),
            "soffice" | "lowriter" | "localc" | "loimpress" | "lodraw" | "lomath" | "lobase"
        )
}

fn is_firefox_key(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "firefox"
            | "firefox-esr"
            | "firefox-bin"
            | "firefox-developer-edition"
            | "firefox-nightly"
            | "org.mozilla.firefox"
            | "firefox_firefox"
    )
}

struct AppIdentityKeys {
    canonical_id: String,
    is_pwa: bool,
    last_segment_lower: Option<String>,
    last_segment_kebab: Option<String>,
    desktop_ids: Vec<String>,
    desktop_names: Vec<String>,
    desktop_wm_classes: Vec<String>,
    desktop_exec_paths: Vec<String>,
    desktop_execs: Vec<String>,
    desktop_scripts: Vec<String>,
    desktop_electron_apps: Vec<String>,
    desktop_flatpak_ids: Vec<String>,
    chromium_brand: Option<ChromiumBrand>,
    is_libreoffice: bool,
    is_firefox: bool,
}

impl AppIdentityKeys {
    fn from_app_id(raw_app_id: &str, desktop_entries: &[DesktopEntryInfo]) -> Self {
        let stripped = strip_desktop_suffix(raw_app_id);
        let canonical_id = stripped.to_ascii_lowercase();
        let is_pwa = is_chromium_pwa_id(stripped);
        let mut keys = Self {
            canonical_id: canonical_id.clone(),
            is_pwa,
            last_segment_lower: None,
            last_segment_kebab: None,
            desktop_ids: Vec::new(),
            desktop_names: Vec::new(),
            desktop_wm_classes: Vec::new(),
            desktop_exec_paths: Vec::new(),
            desktop_execs: Vec::new(),
            desktop_scripts: Vec::new(),
            desktop_electron_apps: Vec::new(),
            desktop_flatpak_ids: Vec::new(),
            chromium_brand: chromium_brand_from_app_id(&canonical_id),
            is_libreoffice: is_libreoffice_key(&canonical_id),
            is_firefox: is_firefox_key(&canonical_id),
        };

        if let Some((_, last)) = stripped.rsplit_once('.') {
            let lower = last.to_ascii_lowercase();
            // Do not split script filenames such as `gtk_fixture.py` into `py`.
            if !is_generic_segment(&lower) {
                let kebab = camel_to_kebab(last);
                if kebab != lower && !is_generic_segment(&kebab) {
                    keys.last_segment_kebab = Some(kebab);
                }
                keys.last_segment_lower = Some(lower);
            }
        }

        for entry in desktop_entries {
            let entry_id = strip_desktop_suffix(&entry.desktop_id).to_ascii_lowercase();
            let id_matches = entry_id == canonical_id;
            let wm_matches = entry
                .startup_wm_class
                .as_deref()
                .is_some_and(|wm| wm.eq_ignore_ascii_case(stripped));
            let flatpak_matches = entry
                .exec
                .flatpak_id
                .as_deref()
                .is_some_and(|fp| fp.eq_ignore_ascii_case(stripped));
            if !(id_matches || wm_matches || flatpak_matches) {
                continue;
            }
            if !entry_id.is_empty() && !keys.desktop_ids.contains(&entry_id) {
                keys.desktop_ids.push(entry_id);
            }
            if !entry.name.trim().is_empty() {
                keys.desktop_names.push(entry.name.trim().to_owned());
            }
            if let Some(ref wm) = entry.startup_wm_class {
                if !wm.trim().is_empty() {
                    keys.desktop_wm_classes.push(wm.trim().to_owned());
                }
            }
            if let Some(ref exec_path) = entry.exec.exec_path {
                if !keys.desktop_exec_paths.contains(exec_path) {
                    keys.desktop_exec_paths.push(exec_path.clone());
                }
            }
            if let Some(ref exec) = entry.exec.exec_basename {
                let lower = exec.to_ascii_lowercase();
                if keys.chromium_brand.is_none() {
                    keys.chromium_brand = chromium_brand_from_app_id(&lower);
                }
                if is_libreoffice_key(&lower) {
                    keys.is_libreoffice = true;
                }
                if is_firefox_key(&lower) {
                    keys.is_firefox = true;
                }
                if !keys.desktop_execs.contains(&lower) {
                    keys.desktop_execs.push(lower);
                }
            }
            if let Some(ref script) = entry.exec.exec_script_basename {
                let lower = script.to_ascii_lowercase();
                if !keys.desktop_scripts.contains(&lower) {
                    keys.desktop_scripts.push(lower);
                }
            }
            if let Some(ref el) = entry.exec.exec_electron_app {
                let lower = el.to_ascii_lowercase();
                if !keys.desktop_electron_apps.contains(&lower) {
                    keys.desktop_electron_apps.push(lower);
                }
            }
            if let Some(ref fp) = entry.exec.flatpak_id {
                let lower = fp.to_ascii_lowercase();
                if !keys.desktop_flatpak_ids.contains(&lower) {
                    keys.desktop_flatpak_ids.push(lower);
                }
            }
        }
        keys
    }

    fn matches_systemd_unit(&self, unit: &SystemdAppUnit) -> bool {
        let unit_id = strip_desktop_suffix(&unit.app_id).to_ascii_lowercase();
        let unit_alias = unit
            .alias
            .as_deref()
            .map(|a| strip_desktop_suffix(a).to_ascii_lowercase());
        let matches_str = |candidate: &str| {
            candidate == self.canonical_id
                || self.desktop_ids.iter().any(|id| id == candidate)
                || self.desktop_flatpak_ids.iter().any(|fp| fp == candidate)
        };
        if matches_str(&unit_id) || unit_alias.as_deref().is_some_and(matches_str) {
            return true;
        }
        if let Some(brand) = self.chromium_brand {
            if self.is_pwa {
                return chromium_brand_from_app_id(&unit_id)
                    .is_some_and(|unit_brand| brand.compatible(unit_brand));
            }
        }
        false
    }

    fn shares_toplevel_group(&self, other: &Self) -> bool {
        if self.canonical_id.is_empty() || other.canonical_id.is_empty() {
            return false;
        }
        if self.canonical_id == other.canonical_id {
            return true;
        }
        if let (Some(a), Some(b)) = (self.chromium_brand, other.chromium_brand) {
            if a.shares_family(b) {
                return true;
            }
        }
        if self.is_libreoffice && other.is_libreoffice {
            return true;
        }
        if self.is_firefox && other.is_firefox {
            return true;
        }
        if !self.desktop_ids.is_empty()
            && self
                .desktop_ids
                .iter()
                .any(|id| other.desktop_ids.contains(id))
        {
            return true;
        }
        if !self.desktop_execs.is_empty()
            && self
                .desktop_execs
                .iter()
                .any(|ex| other.desktop_execs.contains(ex))
        {
            return true;
        }
        if let (Some(a), Some(b)) = (&self.last_segment_lower, &other.last_segment_lower) {
            if a == b {
                return true;
            }
        }
        if let Some(a) = &self.last_segment_lower {
            if other.canonical_id == *a {
                return true;
            }
        }
        if let Some(b) = &other.last_segment_lower {
            if self.canonical_id == *b {
                return true;
            }
        }
        if let Some(a) = &self.last_segment_kebab {
            if other.canonical_id == *a || other.last_segment_kebab.as_deref() == Some(a.as_str()) {
                return true;
            }
        }
        if let Some(b) = &other.last_segment_kebab {
            if self.canonical_id == *b {
                return true;
            }
        }
        false
    }
}

fn process_argv(proc: &ProcessCandidate) -> Vec<String> {
    let mut parts: Vec<String> = proc
        .cmdline
        .split(|&b| b == 0)
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect();
    while parts.last().is_some_and(String::is_empty) {
        parts.pop();
    }
    parts
}

fn process_script_basename(proc: &ProcessCandidate, exe_norm: &str) -> Option<String> {
    if !is_script_interpreter(exe_norm) {
        return None;
    }
    let argv = process_argv(proc);
    if argv.len() < 2 {
        return None;
    }
    let rest: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
    script_basename_from_args(&rest, exe_norm).map(|s| s.to_ascii_lowercase())
}

fn process_electron_app(proc: &ProcessCandidate, exe_norm: &str) -> Option<String> {
    if !is_electron_runtime(exe_norm) {
        return None;
    }
    let argv = process_argv(proc);
    argv.iter()
        .skip(1)
        .find_map(|arg| electron_app_from_arg(arg))
        .map(|s| s.to_ascii_lowercase())
}

/// Confidence tier for matching a single live non-helper process to `keys`.
/// Lower numeric value is higher confidence.
///
/// Crucially, this inspects `/proc/<pid>/exe` (never `/proc/<pid>/comm` alone),
/// so a process calling `prctl(PR_SET_NAME)` cannot impersonate another app.
fn process_match_tier(proc: &ProcessCandidate, keys: &AppIdentityKeys) -> Option<u8> {
    let exe_raw = proc.exe_name.as_deref()?;
    let exe_norm = normalize_exe_name(exe_raw);
    if exe_norm.is_empty() {
        return None;
    }
    let exe_lower = exe_norm.to_ascii_lowercase();
    let exe_stem = strip_bin_suffix(&exe_lower);
    let script = process_script_basename(proc, exe_norm);
    let electron_app = process_electron_app(proc, exe_norm);
    let proc_brand = chromium_brand_from_process(Some(exe_norm), proc.exe_path.as_deref());

    // Tier 0: exact normalized full `Exec=` path match from a `.desktop` entry
    // (strictly outranks basename-only matches so `/tmp/<basename>` cannot tie
    // `/usr/bin/<basename>`).
    if !is_shell_or_interpreter(&exe_lower)
        && proc
            .exe_path
            .as_deref()
            .and_then(normalize_abs_path)
            .is_some_and(|path| keys.desktop_exec_paths.iter().any(|p| p == &path))
    {
        return Some(0);
    }

    // Tier 1: desktop-entry executable / script / Electron app match.
    if !is_shell_or_interpreter(&exe_lower)
        && keys
            .desktop_execs
            .iter()
            .any(|ex| ex == &exe_lower || strip_bin_suffix(ex) == exe_stem)
    {
        return Some(1);
    }
    if let Some(ref sc) = script {
        if keys.desktop_scripts.iter().any(|ds| ds == sc) {
            return Some(1);
        }
    }
    if let Some(ref el) = electron_app {
        if keys.desktop_electron_apps.iter().any(|de| de == el) {
            return Some(1);
        }
    }

    // Tier 2: exact canonical app_id ↔ exe, script, Electron app, or canonical
    // browser/office wrapper binary.
    if !is_shell_or_interpreter(&keys.canonical_id)
        && !is_shell_or_interpreter(&exe_lower)
        && (exe_lower == keys.canonical_id || exe_stem == keys.canonical_id)
    {
        return Some(2);
    }
    if let Some(ref sc) = script {
        if sc == &keys.canonical_id {
            return Some(2);
        }
    }
    if let Some(ref el) = electron_app {
        if el == &keys.canonical_id
            || keys.last_segment_lower.as_deref() == Some(el.as_str())
            || keys.last_segment_kebab.as_deref() == Some(el.as_str())
        {
            return Some(2);
        }
    }
    if let (Some(want), Some(have)) = (keys.chromium_brand, proc_brand) {
        if want == have {
            return Some(2);
        }
        if want.compatible(have) {
            return Some(3);
        }
    }
    if keys.is_libreoffice && exe_lower == "soffice.bin" {
        return Some(2);
    }
    if keys.is_firefox && is_firefox_key(&exe_lower) {
        return Some(2);
    }

    // Tier 3: reverse-DNS last segment (or CamelCase→kebab-case form) against
    // non-interpreter executable or script basename.
    if !is_shell_or_interpreter(&exe_lower)
        && (keys
            .last_segment_lower
            .as_deref()
            .is_some_and(|seg| exe_lower == seg || exe_stem == seg)
            || keys
                .last_segment_kebab
                .as_deref()
                .is_some_and(|seg| exe_lower == seg || exe_stem == seg))
    {
        return Some(3);
    }
    if let Some(ref sc) = script {
        if keys.last_segment_lower.as_deref() == Some(sc.as_str())
            || keys.last_segment_kebab.as_deref() == Some(sc.as_str())
        {
            return Some(3);
        }
    }

    None
}

fn chromium_title_matches(accessible: &str, native: &str) -> bool {
    if native.is_empty() {
        return false;
    }
    accessible == native
        || accessible
            .strip_prefix(native)
            .and_then(|suffix| suffix.strip_prefix(" - "))
            .is_some_and(|profile| {
                !profile.trim().is_empty() && !profile.chars().any(char::is_control)
            })
}

fn web_app_title_matches(accessible: &str, native: &str) -> bool {
    !accessible.is_empty()
        && native
            .strip_suffix(accessible)
            .and_then(|prefix| prefix.strip_suffix(" - "))
            .is_some_and(|app| !app.trim().is_empty() && !app.chars().any(char::is_control))
}

fn atspi_matches_app(window: &AtspiCandidate<'_>, keys: &AppIdentityKeys) -> bool {
    if window.pid.is_none_or(|p| p == 0) {
        return false;
    }
    let app = window.app_name.trim();
    if !app.is_empty() {
        let app_lower = strip_desktop_suffix(app).to_ascii_lowercase();
        if app_lower == keys.canonical_id
            || keys.desktop_ids.iter().any(|id| id == &app_lower)
            || keys
                .desktop_names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(app))
            || keys
                .desktop_wm_classes
                .iter()
                .any(|wm| wm.eq_ignore_ascii_case(app))
            || keys
                .desktop_execs
                .iter()
                .any(|ex| ex == &app_lower || strip_bin_suffix(ex) == strip_bin_suffix(&app_lower))
            || keys.last_segment_lower.as_deref() == Some(app_lower.as_str())
            || keys.last_segment_kebab.as_deref() == Some(app_lower.as_str())
        {
            return true;
        }
    }
    if let (Some(want), Some(have)) = (
        keys.chromium_brand,
        chromium_brand_from_atspi(app, window.exe_name),
    ) {
        if want.compatible(have) {
            return true;
        }
    }
    if let Some(exe) = window.exe_name {
        let exe_lower = normalize_exe_name(exe).to_ascii_lowercase();
        if !is_shell_or_interpreter(&exe_lower) {
            let exe_stem = strip_bin_suffix(&exe_lower);
            if exe_lower == keys.canonical_id
                || exe_stem == keys.canonical_id
                || keys
                    .desktop_execs
                    .iter()
                    .any(|ex| ex == &exe_lower || strip_bin_suffix(ex) == exe_stem)
                || keys
                    .last_segment_lower
                    .as_deref()
                    .is_some_and(|seg| exe_lower == seg || exe_stem == seg)
                || keys
                    .last_segment_kebab
                    .as_deref()
                    .is_some_and(|seg| exe_lower == seg || exe_stem == seg)
            {
                return true;
            }
            if keys.is_libreoffice && exe_lower == "soffice.bin" {
                return true;
            }
            if keys.is_firefox && is_firefox_key(&exe_lower) {
                return true;
            }
        }
    }
    false
}

fn unique_index<T>(items: &[T], claimed: &[bool], predicate: impl Fn(&T) -> bool) -> Option<usize> {
    let mut matches = items
        .iter()
        .enumerate()
        .filter(|(index, item)| !claimed[*index] && predicate(item));
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some(index)
}

fn sole_unclaimed<T>(
    items: &[T],
    claimed: &[bool],
    mut predicate: impl FnMut(&T) -> bool,
) -> Option<usize> {
    let mut matches = items.iter().enumerate().filter(|(_, item)| predicate(item));
    let (index, _) = matches.next()?;
    (matches.next().is_none() && !claimed[index]).then_some(index)
}

/// Step 1: exact AT-SPI title / `app_id == app_name` pairing, preserving the
/// existing `ext_toplevel::merge_atspi_records` semantics for both capturable
/// (`unambiguous = true`) and fallback (`unambiguous = false`) listings.
pub(crate) fn match_atspi_exact(
    toplevels: &[ToplevelInput<'_>],
    atspi: &[AtspiCandidate<'_>],
    unambiguous: bool,
) -> ExactAtspiResult {
    let mut claimed = vec![false; atspi.len()];
    let mut matched = vec![None; toplevels.len()];

    let unique_title: Vec<bool> = toplevels
        .iter()
        .map(|tl| {
            toplevels
                .iter()
                .filter(|other| other.title == tl.title)
                .count()
                == 1
        })
        .collect();
    let unique_app_id: Vec<bool> = toplevels
        .iter()
        .map(|tl| {
            toplevels
                .iter()
                .filter(|other| other.app_id == tl.app_id)
                .count()
                == 1
        })
        .collect();

    for (position, tl) in toplevels.iter().enumerate() {
        let title_matches = |w: &AtspiCandidate<'_>| !tl.title.is_empty() && w.title == tl.title;
        let app_id_matches =
            |w: &AtspiCandidate<'_>| !tl.app_id.is_empty() && w.app_name == tl.app_id;
        let found = if unambiguous {
            unique_title[position]
                .then(|| sole_unclaimed(atspi, &claimed, title_matches))
                .flatten()
                .or_else(|| {
                    unique_app_id[position]
                        .then(|| sole_unclaimed(atspi, &claimed, app_id_matches))
                        .flatten()
                })
        } else {
            atspi
                .iter()
                .enumerate()
                .find_map(|(index, w)| (!claimed[index] && title_matches(w)).then_some(index))
                .or_else(|| unique_index(atspi, &claimed, app_id_matches))
        };
        if let Some(index) = found {
            claimed[index] = true;
            matched[position] = Some(ToplevelMatch::Atspi(index));
        }
    }

    ExactAtspiResult {
        matched,
        claimed_atspi: claimed,
    }
}

fn wayland_display_matches(proc_val: &str, session_val: &str) -> bool {
    let p = proc_val.trim();
    let s = session_val.trim();
    if p.is_empty() || s.is_empty() {
        return false;
    }
    if p == s {
        return true;
    }
    if !p.starts_with('/') || !s.starts_with('/') {
        let pb = p.rsplit('/').next().unwrap_or(p);
        let sb = s.rsplit('/').next().unwrap_or(s);
        return pb == sb;
    }
    false
}

fn display_matches(proc_val: &str, session_val: &str) -> bool {
    fn norm(s: &str) -> &str {
        let s = s.trim();
        s.strip_suffix(".0").unwrap_or(s)
    }
    let p = norm(proc_val);
    let s = norm(session_val);
    !p.is_empty() && p == s
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnvCompat {
    /// Explicitly matches the session's `WAYLAND_DISPLAY` (or X11 `DISPLAY`
    /// for XWayland).
    ExplicitMatch,
    /// `environ` unreadable, display var unset, or a verified Flatpak cgroup
    /// with remapped `wayland-0` — does not contradict the session, and never
    /// outranks an [`Self::ExplicitMatch`].
    Compatible,
    /// Explicitly targets a different `WAYLAND_DISPLAY` (or `DISPLAY` when
    /// checking XWayland), or a Flatpak when a nested non-default Wayland
    /// session coexists with an outer session.
    Conflict,
}

fn check_env_compat(
    proc: &ProcessCandidate,
    env: Option<&ProcessEnvHint>,
    session: &SessionContext<'_>,
    check_x11_display: bool,
) -> EnvCompat {
    let Some(env) = env else {
        return EnvCompat::Compatible;
    };
    let unit_flatpak = proc.systemd_unit.as_ref().is_some_and(|u| u.is_flatpak);
    if unit_flatpak {
        // Flatpak remaps the host Wayland socket to `wayland-0` inside its
        // sandbox. Gate this exemption strictly on the verified cgroup (never
        // on `FLATPAK_ID` / `container=flatpak` in `environ`), return
        // `Compatible` (never `ExplicitMatch`) so it never outranks genuine
        // same-session matches, and fail closed when a nested non-default
        // `WAYLAND_DISPLAY` coexists with an outer session.
        if let Some(want) = session.wayland_display {
            if !wayland_display_matches(want, "wayland-0") && session.has_other_wayland_session {
                return EnvCompat::Conflict;
            }
            if let Some(have) = env.wayland_display.as_deref() {
                if !env.has_wayland_socket
                    && !wayland_display_matches(have, "wayland-0")
                    && !wayland_display_matches(have, want)
                {
                    return EnvCompat::Conflict;
                }
            }
        }
        return EnvCompat::Compatible;
    }
    if let (Some(want), Some(have)) = (session.wayland_display, env.wayland_display.as_deref()) {
        if !env.has_wayland_socket {
            if wayland_display_matches(have, want) {
                return EnvCompat::ExplicitMatch;
            }
            return EnvCompat::Conflict;
        }
    }
    if check_x11_display {
        if let (Some(want), Some(have)) = (session.display, env.display.as_deref()) {
            if display_matches(have, want) {
                return EnvCompat::ExplicitMatch;
            }
            return EnvCompat::Conflict;
        }
    }
    EnvCompat::Compatible
}

fn filter_by_session_env<'a>(
    candidates: Vec<&'a ProcessCandidate>,
    session: &SessionContext<'_>,
    env_cache: &mut HashMap<u32, Option<ProcessEnvHint>>,
    env_of: &mut impl FnMut(u32) -> Option<ProcessEnvHint>,
) -> Vec<&'a ProcessCandidate> {
    if candidates.is_empty() {
        return candidates;
    }
    let mut kept = Vec::with_capacity(candidates.len());
    let mut explicit = Vec::new();
    for proc in candidates {
        let env = env_cache
            .entry(proc.pid)
            .or_insert_with(|| env_of(proc.pid))
            .as_ref();
        match check_env_compat(proc, env, session, false) {
            EnvCompat::ExplicitMatch => {
                explicit.push(proc);
                kept.push(proc);
            }
            EnvCompat::Compatible => kept.push(proc),
            EnvCompat::Conflict => {}
        }
    }
    // If multiple candidates remain and exactly one explicitly names our
    // Wayland display (while the rest have neither WAYLAND_DISPLAY nor
    // DISPLAY, e.g. a headless SSH process), prefer the session-matched one.
    if kept.len() > 1 && !explicit.is_empty() {
        let others_have_display = kept.iter().any(|proc| {
            let is_explicit = explicit.iter().any(|e| e.pid == proc.pid);
            if is_explicit {
                return false;
            }
            let Some(Some(env)) = env_cache.get(&proc.pid) else {
                // Unreadable environ cannot be ruled out.
                return true;
            };
            env.wayland_display.is_some() || env.display.is_some() || env.has_wayland_socket
        });
        if !others_have_display {
            return explicit;
        }
    }
    kept
}

fn atspi_pid_in_session(
    pid: Option<u32>,
    proc_by_pid: &HashMap<u32, &ProcessCandidate>,
    session: &SessionContext<'_>,
    env_cache: &mut HashMap<u32, Option<ProcessEnvHint>>,
    env_of: &mut impl FnMut(u32) -> Option<ProcessEnvHint>,
) -> bool {
    let Some(pid) = pid.filter(|&p| p > 1) else {
        return false;
    };
    let Some(&proc) = proc_by_pid.get(&pid) else {
        return false;
    };
    let env = env_cache.entry(pid).or_insert_with(|| env_of(pid)).as_ref();
    check_env_compat(proc, env, session, false) != EnvCompat::Conflict
}

fn toplevel_group_count(
    keys: &AppIdentityKeys,
    keys_by_toplevel: &[Option<AppIdentityKeys>],
) -> usize {
    // Count empty-`app_id` siblings (`None`) conservatively, matching Step 3,
    // because an unlabelled sibling toplevel cannot be proved to belong to a
    // different application.
    keys_by_toplevel
        .iter()
        .filter(|other| {
            other
                .as_ref()
                .is_none_or(|ok| keys.shares_toplevel_group(ok))
        })
        .count()
}

/// Steps 2–4: correlate toplevels left unmatched after [`match_atspi_exact`],
/// using normalized AT-SPI pairing, XWayland `(title, app_id)` pairing,
/// systemd user application units, and `/proc` executable / desktop-entry
/// correlation.
///
/// When `complete` is `false` (for example the compositor finished the manager
/// or omitted a handle without an identifier), returns without adding new
/// matches so uniqueness is never assumed from a truncated listing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn correlate_unmatched(
    toplevels: &[ToplevelInput<'_>],
    complete: bool,
    atspi: &[AtspiCandidate<'_>],
    x11: &[X11Candidate<'_>],
    processes: &[ProcessCandidate],
    desktop_entries: &[DesktopEntryInfo],
    session: &SessionContext<'_>,
    exact: ExactAtspiResult,
    mut env_of: impl FnMut(u32) -> Option<ProcessEnvHint>,
    mut has_socket_fd: impl FnMut(u32) -> bool,
) -> ExactAtspiResult {
    let ExactAtspiResult {
        mut matched,
        mut claimed_atspi,
    } = exact;

    if !complete
        || !matched
            .iter()
            .enumerate()
            .any(|(i, m)| m.is_none() && !toplevels[i].app_id.trim().is_empty())
    {
        return ExactAtspiResult {
            matched,
            claimed_atspi,
        };
    }

    let keys_by_toplevel: Vec<Option<AppIdentityKeys>> = toplevels
        .iter()
        .map(|tl| {
            (!tl.app_id.trim().is_empty())
                .then(|| AppIdentityKeys::from_app_id(tl.app_id, desktop_entries))
        })
        .collect();

    // Filter processes once to live, same-UID, non-self thread-group leaders
    // before Step 2 so AT-SPI candidates are also verified against live
    // ownership and display-session compatibility.
    let valid_procs: Vec<&ProcessCandidate> = processes
        .iter()
        .filter(|p| p.pid > 1 && p.pid != session.self_pid && p.uid == session.effective_uid)
        .collect();
    let proc_by_pid: HashMap<u32, &ProcessCandidate> =
        valid_procs.iter().map(|&p| (p.pid, p)).collect();
    let helper_pids: HashSet<u32> = valid_procs
        .iter()
        .filter(|&&p| is_non_window_helper_process(p))
        .map(|p| p.pid)
        .collect();
    let eligible_procs: Vec<&ProcessCandidate> = valid_procs
        .iter()
        .copied()
        .filter(|p| !helper_pids.contains(&p.pid))
        .collect();

    let mut env_cache: HashMap<u32, Option<ProcessEnvHint>> = HashMap::new();
    let mut socket_cache: HashMap<u32, bool> = HashMap::new();

    // ── Step 2a: Globally unique Chromium / PWA title + brand AT-SPI match ───
    for (i, tl) in toplevels.iter().enumerate() {
        if matched[i].is_some() || tl.title.is_empty() {
            continue;
        }
        let Some(ref keys) = keys_by_toplevel[i] else {
            continue;
        };
        let Some(brand) = keys.chromium_brand else {
            continue;
        };
        let pair_ok =
            |tl_cand: &ToplevelInput<'_>, keys_cand: &AppIdentityKeys, w: &AtspiCandidate<'_>| {
                let Some(cand_brand) = keys_cand.chromium_brand else {
                    return false;
                };
                let Some(w_brand) = chromium_brand_from_atspi(w.app_name, w.exe_name) else {
                    return false;
                };
                w.pid.is_some_and(|p| p != 0)
                    && cand_brand.compatible(w_brand)
                    && (chromium_title_matches(w.title, tl_cand.title)
                        || (keys_cand.is_pwa && web_app_title_matches(w.title, tl_cand.title)))
            };
        let Some(a_idx) = sole_unclaimed(atspi, &claimed_atspi, |w| {
            pair_ok(tl, keys, w)
                && atspi_pid_in_session(w.pid, &proc_by_pid, session, &mut env_cache, &mut env_of)
        }) else {
            continue;
        };
        let target_atspi = &atspi[a_idx];
        let native_matches = toplevels
            .iter()
            .enumerate()
            .filter(|(j, other)| {
                keys_by_toplevel[*j].as_ref().is_some_and(|ok| {
                    ok.chromium_brand.is_some_and(|ob| brand.shares_family(ob))
                        && pair_ok(other, ok, target_atspi)
                })
            })
            .count();
        if native_matches == 1 {
            claimed_atspi[a_idx] = true;
            matched[i] = Some(ToplevelMatch::Atspi(a_idx));
        }
    }

    // ── Step 2b: Globally unique normalized app-identity AT-SPI match ────────
    for (i, _) in toplevels.iter().enumerate() {
        if matched[i].is_some() {
            continue;
        }
        let Some(ref keys) = keys_by_toplevel[i] else {
            continue;
        };
        if toplevel_group_count(keys, &keys_by_toplevel) != 1 {
            continue;
        }
        let Some(a_idx) = sole_unclaimed(atspi, &claimed_atspi, |w| {
            atspi_matches_app(w, keys)
                && atspi_pid_in_session(w.pid, &proc_by_pid, session, &mut env_cache, &mut env_of)
        }) else {
            continue;
        };
        let target_atspi = &atspi[a_idx];
        // Never bind if another toplevel shares this AT-SPI window's exact
        // title (keeps repeated-title ambiguity fail-closed).
        let title_collision = !target_atspi.title.is_empty()
            && toplevels
                .iter()
                .enumerate()
                .any(|(j, other)| j != i && other.title == target_atspi.title);
        if title_collision {
            continue;
        }
        claimed_atspi[a_idx] = true;
        matched[i] = Some(ToplevelMatch::Atspi(a_idx));
    }

    // ── Step 3: Globally unique XWayland (title, app_id) match ───────────────
    if !x11.is_empty() {
        let mut claimed_x11 = vec![false; x11.len()];
        for (i, tl) in toplevels.iter().enumerate() {
            if matched[i].is_some() || tl.title.is_empty() || tl.app_id.trim().is_empty() {
                continue;
            }
            let native_count = toplevels
                .iter()
                .filter(|other| {
                    other.title == tl.title
                        && (other.app_id.eq_ignore_ascii_case(tl.app_id)
                            || other.app_id.trim().is_empty())
                })
                .count();
            if native_count != 1 {
                continue;
            }
            let x11_matches = |xw: &X11Candidate<'_>| {
                xw.title == tl.title && xw.app_name.eq_ignore_ascii_case(tl.app_id)
            };
            let Some(x_idx) = sole_unclaimed(x11, &claimed_x11, x11_matches) else {
                continue;
            };
            let Some(pid) = x11[x_idx].pid.filter(|&p| p > 1) else {
                continue;
            };
            let Some(&proc) = proc_by_pid.get(&pid) else {
                continue;
            };
            if helper_pids.contains(&pid) {
                continue;
            }
            let env = env_cache.entry(pid).or_insert_with(|| env_of(pid)).as_ref();
            if check_env_compat(proc, env, session, true) == EnvCompat::Conflict {
                continue;
            }
            claimed_x11[x_idx] = true;
            matched[i] = Some(ToplevelMatch::Pid(pid));
        }
    }

    // PIDs already bound in Steps 1–3; Step 4 will not steal them.
    let prior_pids: HashSet<u32> = matched
        .iter()
        .filter_map(|m| match *m {
            Some(ToplevelMatch::Atspi(idx)) => atspi[idx].pid.filter(|&p| p != 0),
            Some(ToplevelMatch::Pid(pid)) => Some(pid),
            None => None,
        })
        .collect();

    // ── Step 4: Systemd user unit + /proc executable / desktop-entry match ───
    let mut step4_picks: Vec<(usize, u32)> = Vec::new();
    for (i, _) in toplevels.iter().enumerate() {
        if matched[i].is_some() {
            continue;
        }
        let Some(ref keys) = keys_by_toplevel[i] else {
            continue;
        };
        if toplevel_group_count(keys, &keys_by_toplevel) != 1 {
            continue;
        }

        // If AT-SPI already reports windows for multiple distinct PIDs matching
        // this app, stay fail-closed.
        let atspi_matching_pids: HashSet<u32> = atspi
            .iter()
            .filter(|w| atspi_matches_app(w, keys))
            .filter_map(|w| w.pid.filter(|&p| p != 0))
            .collect();
        if atspi_matching_pids.len() > 1 {
            continue;
        }

        // Gather systemd user units matching `keys`.
        let mut by_unit: HashMap<&str, Vec<&ProcessCandidate>> = HashMap::new();
        for &proc in &valid_procs {
            if let Some(ref unit) = proc.systemd_unit {
                if keys.matches_systemd_unit(unit) {
                    by_unit.entry(&unit.unit_path).or_default().push(proc);
                }
            }
        }

        let mut resolved_pid = None;
        if !by_unit.is_empty() {
            let mut combined: Vec<(u8, &ProcessCandidate)> = Vec::new();
            for unit_procs in by_unit.values() {
                let in_unit: HashSet<u32> = unit_procs.iter().map(|p| p.pid).collect();
                // Effective roots: non-helper processes whose nearest
                // non-helper ancestor sits outside this systemd unit.
                // Require a readable `/proc/<pid>/exe` and real executable /
                // script / Electron corroboration; fail closed if a scope only
                // contains uncorroborated binaries, shells, interpreters, or
                // orphaned children.
                for &p in unit_procs {
                    if helper_pids.contains(&p.pid) || p.exe_name.is_none() {
                        continue;
                    }
                    let mut cur = p.ppid;
                    let mut depth = 0;
                    let mut is_root = true;
                    while cur > 1 && in_unit.contains(&cur) && depth < 64 {
                        if !helper_pids.contains(&cur) {
                            is_root = false;
                            break;
                        }
                        cur = proc_by_pid.get(&cur).map_or(0, |parent| parent.ppid);
                        depth += 1;
                    }
                    if !is_root {
                        continue;
                    }
                    let Some(tier) = process_match_tier(p, keys) else {
                        continue;
                    };
                    let env = env_cache
                        .entry(p.pid)
                        .or_insert_with(|| env_of(p.pid))
                        .as_ref();
                    if check_env_compat(p, env, session, false) != EnvCompat::Conflict {
                        combined.push((tier, p));
                    }
                }
            }

            // Also include any corroborated non-helper process outside the
            // systemd units (e.g. a second instance launched directly from a
            // shell) so a single scope never hides a second live instance.
            let seen: HashSet<u32> = combined.iter().map(|(_, p)| p.pid).collect();
            for &p in &eligible_procs {
                if seen.contains(&p.pid) {
                    continue;
                }
                let Some(tier) = process_match_tier(p, keys) else {
                    continue;
                };
                let env = env_cache
                    .entry(p.pid)
                    .or_insert_with(|| env_of(p.pid))
                    .as_ref();
                if check_env_compat(p, env, session, false) != EnvCompat::Conflict {
                    combined.push((tier, p));
                }
            }

            if let Some(min_tier) = combined.iter().map(|(tier, _)| *tier).min() {
                let best: Vec<&ProcessCandidate> = combined
                    .into_iter()
                    .filter_map(|(tier, p)| (tier == min_tier).then_some(p))
                    .collect();
                let mut filtered =
                    filter_by_session_env(best, session, &mut env_cache, &mut env_of);
                filtered.retain(|p| {
                    *socket_cache
                        .entry(p.pid)
                        .or_insert_with(|| has_socket_fd(p.pid))
                });
                // If `GIO_LAUNCHED_DESKTOP_FILE` (with matching PID) uniquely
                // pins one already-corroborated, best-tier, socket-holding
                // root among several inside the exact same systemd unit,
                // prefer it (never across separate units or uncorroborated
                // processes).
                if filtered.len() > 1 {
                    let shared_unit = filtered
                        .first()
                        .and_then(|p| p.systemd_unit.as_ref().map(|u| u.unit_path.as_str()));
                    let all_same_corroborated_unit = shared_unit.is_some()
                        && filtered.iter().all(|p| {
                            p.systemd_unit.as_ref().map(|u| u.unit_path.as_str()) == shared_unit
                                && p.exe_name.is_some()
                                && process_match_tier(p, keys).is_some()
                        });
                    if all_same_corroborated_unit {
                        let gio_pinned: Vec<&ProcessCandidate> = filtered
                            .iter()
                            .copied()
                            .filter(|p| {
                                env_cache
                                    .entry(p.pid)
                                    .or_insert_with(|| env_of(p.pid))
                                    .as_ref()
                                    .and_then(|e| e.gio_desktop_id.as_deref())
                                    .is_some_and(|id| {
                                        let lower = id.to_ascii_lowercase();
                                        lower == keys.canonical_id
                                            || keys.desktop_ids.contains(&lower)
                                    })
                            })
                            .collect();
                        if gio_pinned.len() == 1 {
                            filtered = gio_pinned;
                        }
                    }
                }

                let distinct: HashSet<u32> = filtered.iter().map(|p| p.pid).collect();
                if distinct.len() == 1 {
                    resolved_pid = distinct.into_iter().next();
                } else if distinct.len() > 1 {
                    // Multiple corroborated candidates remain: stay fail-closed
                    // (do not fall through to Step 4b).
                    continue;
                }
            }
        }

        // Sub-step 4b: Direct /proc executable / desktop-entry / script /
        // Electron / Chromium-brand tiered matching when no systemd unit
        // yielded a candidate. Filter conflicting WAYLAND_DISPLAY sessions
        // before selecting the best tier so a process in another nested
        // compositor cannot shadow one in our session.
        if resolved_pid.is_none() {
            let tiered: Vec<(u8, &ProcessCandidate)> = eligible_procs
                .iter()
                .copied()
                .filter_map(|proc| {
                    let tier = process_match_tier(proc, keys)?;
                    let env = env_cache
                        .entry(proc.pid)
                        .or_insert_with(|| env_of(proc.pid))
                        .as_ref();
                    (check_env_compat(proc, env, session, false) != EnvCompat::Conflict)
                        .then_some((tier, proc))
                })
                .collect();
            if let Some(min_tier) = tiered.iter().map(|(tier, _)| *tier).min() {
                let best: Vec<&ProcessCandidate> = tiered
                    .into_iter()
                    .filter_map(|(tier, proc)| (tier == min_tier).then_some(proc))
                    .collect();
                let mut filtered =
                    filter_by_session_env(best, session, &mut env_cache, &mut env_of);
                filtered.retain(|p| {
                    *socket_cache
                        .entry(p.pid)
                        .or_insert_with(|| has_socket_fd(p.pid))
                });
                if filtered.len() == 1 {
                    resolved_pid = Some(filtered[0].pid);
                }
            }
        }

        let Some(pid) = resolved_pid else {
            continue;
        };
        if prior_pids.contains(&pid) {
            continue;
        }
        if atspi_matching_pids
            .iter()
            .any(|&atspi_pid| atspi_pid != pid)
        {
            continue;
        }
        step4_picks.push((i, pid));
    }

    // Post-pass: require 1-to-1 uniqueness across Step 4 picks so iteration
    // order can never assign the same PID to two distinct unattributed windows.
    let mut pick_counts: HashMap<u32, usize> = HashMap::new();
    for &(_, pid) in &step4_picks {
        *pick_counts.entry(pid).or_default() += 1;
    }
    for (i, pid) in step4_picks {
        if pick_counts.get(&pid).copied() == Some(1) {
            matched[i] = Some(ToplevelMatch::Pid(pid));
        }
    }

    ExactAtspiResult {
        matched,
        claimed_atspi,
    }
}

/// Full 4-tier correlation entry point (Step 1 + Steps 2–4) with the socket-fd
/// check failing open for pure unit tests that do not test `/proc/<pid>/fd`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn correlate_toplevels(
    toplevels: &[ToplevelInput<'_>],
    complete: bool,
    atspi: &[AtspiCandidate<'_>],
    x11: &[X11Candidate<'_>],
    processes: &[ProcessCandidate],
    desktop_entries: &[DesktopEntryInfo],
    session: &SessionContext<'_>,
    unambiguous_atspi: bool,
    env_of: impl FnMut(u32) -> Option<ProcessEnvHint>,
) -> ExactAtspiResult {
    let exact = match_atspi_exact(toplevels, atspi, unambiguous_atspi);
    correlate_unmatched(
        toplevels,
        complete,
        atspi,
        x11,
        processes,
        desktop_entries,
        session,
        exact,
        env_of,
        |_| true,
    )
}

/// Classify Umbriel window PID ownership from a single compositor snapshot,
/// failing closed (`Mismatch { owner_pid: None }`) when the window is absent
/// from the snapshot, the owning process is no longer live, or a previously
/// recorded `process_instance_id` no longer matches (PID recycled).
pub(crate) fn umbriel_window_pid_ownership(
    pid: u32,
    snapshot_owner_pid: Option<u32>,
    recorded_instance: Option<u64>,
    mut instance_of: impl FnMut(u32) -> Option<u64>,
    mut is_live: impl FnMut(u32) -> bool,
) -> PidOwnership {
    let Some(owner_pid) = snapshot_owner_pid else {
        return PidOwnership::Mismatch { owner_pid: None };
    };
    if pid == 0 || owner_pid == 0 {
        return PidOwnership::Mismatch { owner_pid: None };
    }
    if owner_pid == pid {
        if !is_live(pid) {
            return PidOwnership::Mismatch { owner_pid: None };
        }
        let Some(current_instance) = instance_of(pid) else {
            return PidOwnership::Mismatch { owner_pid: None };
        };
        if recorded_instance.is_some_and(|recorded| recorded != current_instance) {
            return PidOwnership::Mismatch { owner_pid: None };
        }
        PidOwnership::Verified
    } else if is_live(owner_pid) {
        PidOwnership::Mismatch {
            owner_pid: Some(owner_pid),
        }
    } else {
        PidOwnership::Mismatch { owner_pid: None }
    }
}

/// Update one `(pid, xid) -> process_instance_id` entry from a live Wayland
/// window listing.
///
/// When `pid` is `Some` and live, replace any older PID bound to `xid`. When
/// `pid` is `None`, evict every stale binding for `xid` so an old `(P1, xid)`
/// entry cannot linger once attribution becomes ambiguous or unproven.
pub(crate) fn update_listed_window_registry(
    registry: &mut HashMap<(u32, u64), u64>,
    xid: u64,
    pid: Option<u32>,
    instance_of: impl FnOnce(u32) -> Option<u64>,
) {
    match pid {
        Some(pid) => {
            if let Some(instance_id) = instance_of(pid) {
                registry.retain(|&(existing_pid, existing_xid), _| {
                    existing_xid != xid || existing_pid == pid
                });
                registry.insert((pid, xid), instance_id);
            }
        }
        None => {
            registry.retain(|&(_, existing_xid), _| existing_xid != xid);
        }
    }
}

/// Verify that an `ext-foreign-toplevel-list-v1` capture requesting an explicit
/// `pid` matches a live, previously recorded owner of `window_id`.
///
/// Mirrors [`crate::wlr_foreign_toplevel::verify_pid_ownership`] so callers
/// passing an explicit `pid` never receive pixels of an unattributed toplevel,
/// another process's window, or a recycled PID.
pub(crate) fn verify_capture_ownership(
    pid: u32,
    window_id: u64,
    ownership: PidOwnership,
) -> anyhow::Result<()> {
    if pid == 0 {
        anyhow::bail!("a nonzero target pid is required to confirm Wayland window {window_id}");
    }
    match ownership {
        PidOwnership::Verified => Ok(()),
        PidOwnership::Mismatch {
            owner_pid: Some(owner),
        } => anyhow::bail!("Wayland window {window_id} belongs to pid {owner}, not pid {pid}"),
        PidOwnership::Mismatch { owner_pid: None } => {
            anyhow::bail!("Wayland window {window_id} is not owned by live pid {pid}")
        }
        PidOwnership::Unknown => anyhow::bail!(
            "cannot verify that Wayland window {window_id} belongs to pid {pid}; \
             ext-foreign-toplevel-list-v1 omits client PIDs and no unambiguous owner was recorded"
        ),
    }
}

/// Actionable error returned by `get_window_state` when `window_id` is a live
/// `ext-foreign-toplevel-list-v1` toplevel whose `pid` remained `null` because
/// ownership could not be unambiguously proven.
pub(crate) fn unattributed_toplevel_message(pid: u32, window_id: u64) -> String {
    format!(
        "Window target pid {pid}, window_id {window_id} cannot be verified: the Wayland \
         compositor lists this window through ext-foreign-toplevel-list-v1 without a client \
         PID, and it could not be unambiguously matched to pid {pid} (for example, AT-SPI is \
         disabled or multiple matching instances are running). Refusing to guess; enable AT-SPI \
         or close duplicate instances and refresh list_windows."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> SessionContext<'static> {
        SessionContext {
            self_pid: 10,
            effective_uid: 1000,
            wayland_display: Some("wayland-1"),
            display: Some(":1"),
            has_other_wayland_session: false,
        }
    }

    fn proc_entry(pid: u32, ppid: u32, exe: &str, cmdline: &[u8]) -> ProcessCandidate {
        let exe_name = exe.rsplit('/').next().unwrap_or(exe).to_owned();
        let comm = exe_name.chars().take(15).collect();
        ProcessCandidate {
            pid,
            ppid,
            uid: 1000,
            comm,
            exe_name: Some(exe_name),
            exe_path: Some(exe.to_owned()),
            cmdline: cmdline.to_vec(),
            is_chromium_or_electron: false,
            systemd_unit: None,
        }
    }

    fn with_cgroup(mut p: ProcessCandidate, cgroup: &str) -> ProcessCandidate {
        p.systemd_unit = parse_systemd_app_unit(cgroup, p.uid);
        p
    }

    fn desktop(id: &str, name: &str, exec: &str, wm: Option<&str>) -> DesktopEntryInfo {
        DesktopEntryInfo {
            desktop_id: id.to_owned(),
            name: name.to_owned(),
            startup_wm_class: wm.map(str::to_owned),
            exec: parse_desktop_exec(exec),
        }
    }

    fn no_env(_: u32) -> Option<ProcessEnvHint> {
        None
    }

    #[test]
    fn parses_systemd_user_scopes_services_flatpak_dbus_and_snap() {
        let uid = 1000;
        let cosmic = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-COSMIC-com.system76.CosmicTerm-800123.scope\n",
            uid,
        )
        .unwrap();
        assert_eq!(cosmic.app_id, "com.system76.CosmicTerm");
        assert!(!cosmic.is_flatpak);

        let cosmic_uuid = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-cosmic-com.system76.CosmicFiles-550e8400-e29b-41d4-a716-446655440000.scope",
            uid,
        )
        .unwrap();
        assert_eq!(cosmic_uuid.app_id, "com.system76.CosmicFiles");

        let bare = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.gnome.Calculator-42.scope",
            uid,
        )
        .unwrap();
        assert_eq!(bare.app_id, "org.gnome.Calculator");

        let escaped = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-google\\x2dchrome-9911.scope",
            uid,
        )
        .unwrap();
        assert_eq!(escaped.app_id, "google-chrome");

        let service = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.system76.CosmicTerm@autostart.service",
            uid,
        )
        .unwrap();
        assert_eq!(service.app_id, "com.system76.CosmicTerm");

        let flatpak_sub = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.mozilla.firefox-12345.scope/app",
            uid,
        )
        .unwrap();
        assert_eq!(flatpak_sub.app_id, "org.mozilla.firefox");
        assert!(flatpak_sub.is_flatpak);
        assert!(flatpak_sub
            .unit_path
            .ends_with("app-flatpak-org.mozilla.firefox-12345.scope"));

        let dbus = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/dbus-:1.2-org.gnome.TextEditor@0.service",
            uid,
        )
        .unwrap();
        assert_eq!(dbus.app_id, "org.gnome.TextEditor");

        let snap = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/snap.firefox.firefox-550e8400-e29b-41d4-a716-446655440000.scope",
            uid,
        )
        .unwrap();
        assert_eq!(snap.app_id, "firefox_firefox");
        assert_eq!(snap.alias.as_deref(), Some("firefox"));

        // cgroup v1 fallback.
        let v1 = parse_systemd_app_unit(
            "5:cpu:/\n1:name=systemd:/user.slice/user-1000.slice/user@1000.service/app-foot-77.scope\n",
            uid,
        )
        .unwrap();
        assert_eq!(v1.app_id, "foot");

        // Reject other user's slice, system slice, and non-app scopes.
        assert_eq!(
            parse_systemd_app_unit(
                "0::/user.slice/user-1001.slice/user@1001.service/app.slice/app-foot-77.scope",
                uid,
            ),
            None
        );
        assert_eq!(
            parse_systemd_app_unit("0::/system.slice/app-foot-77.scope", uid),
            None
        );
        assert_eq!(
            parse_systemd_app_unit("0::/user.slice/user-1000.slice/session-2.scope", uid,),
            None
        );
        assert_eq!(
            parse_systemd_app_unit(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-bad\\x00id-1.scope",
                uid,
            ),
            None
        );
    }

    #[test]
    fn parses_proc_status_strictly() {
        let ok = "Name:\tcosmic-term\nState:\tS (sleeping)\nTgid:\t42\nPPid:\t10\nUid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(
            parse_proc_status(42, ok, 1000),
            Some(ProcStatusInfo {
                ppid: 10,
                uid: 1000,
                comm: "cosmic-term".into(),
            })
        );
        // Secondary thread, zombie, kthread, wrong UID, setuid-root, PID 1.
        assert_eq!(parse_proc_status(43, ok, 1000), None);
        assert_eq!(
            parse_proc_status(42, &ok.replace("S (sleeping)", "Z (zombie)"), 1000),
            None
        );
        assert_eq!(
            parse_proc_status(42, &format!("{ok}Kthread:\t1\n"), 1000),
            None
        );
        assert_eq!(parse_proc_status(42, ok, 1001), None);
        assert_eq!(
            parse_proc_status(
                42,
                &ok.replace("1000\t1000\t1000\t1000", "1000\t0\t0\t0"),
                1000
            ),
            None
        );
        assert_eq!(parse_proc_status(1, ok, 1000), None);
    }

    #[test]
    fn parses_desktop_exec_variants() {
        assert_eq!(
            parse_desktop_exec("\"/opt/My App/my-app\" --new-window %U"),
            ParsedDesktopExec {
                exec_path: Some("/opt/My App/my-app".into()),
                exec_basename: Some("my-app".into()),
                ..Default::default()
            }
        );
        assert_eq!(
            parse_desktop_exec(
                "/usr/bin/env -u WAYLAND_DISPLAY BAMF_DESKTOP_FILE_HINT=/a.desktop /snap/bin/firefox %u"
            ),
            ParsedDesktopExec {
                exec_path: Some("/snap/bin/firefox".into()),
                exec_basename: Some("firefox".into()),
                ..Default::default()
            }
        );
        assert_eq!(
            parse_desktop_exec(
                "/usr/bin/flatpak run --branch=stable --command=gimp-2.10 --file-forwarding org.gimp.GIMP @@u %U @@"
            ),
            ParsedDesktopExec {
                exec_basename: Some("gimp-2.10".into()),
                flatpak_id: Some("org.gimp.GIMP".into()),
                ..Default::default()
            }
        );
        assert_eq!(
            parse_desktop_exec("/usr/bin/python3 /usr/bin/gnome-tweaks"),
            ParsedDesktopExec {
                exec_script_basename: Some("gnome-tweaks".into()),
                ..Default::default()
            }
        );
        assert_eq!(
            parse_desktop_exec("/usr/bin/electron31 /usr/lib/obsidian/resources/app.asar %U"),
            ParsedDesktopExec {
                exec_electron_app: Some("obsidian".into()),
                ..Default::default()
            }
        );
        assert_eq!(
            parse_desktop_exec("sh -c 'exec /usr/bin/foo'"),
            ParsedDesktopExec::default()
        );
    }

    #[test]
    fn parses_environ_hint_and_gates_gio_desktop_file_on_pid() {
        let raw = b"WAYLAND_DISPLAY=wayland-1\0DISPLAY=:1\0GIO_LAUNCHED_DESKTOP_FILE=/usr/share/applications/org.gnome.Calculator.desktop\0GIO_LAUNCHED_DESKTOP_FILE_PID=500\0";
        let owner = parse_environ_hint(raw, 500);
        assert_eq!(owner.wayland_display.as_deref(), Some("wayland-1"));
        assert_eq!(owner.display.as_deref(), Some(":1"));
        assert_eq!(
            owner.gio_desktop_id.as_deref(),
            Some("org.gnome.Calculator")
        );
        // Child process inherits GIO_LAUNCHED_DESKTOP_FILE with parent PID -> ignored.
        let child = parse_environ_hint(raw, 501);
        assert_eq!(child.gio_desktop_id, None);
    }

    #[test]
    fn resolves_cosmic_term_and_chromium_pwa_like_issue_9668() {
        let toplevels = [
            ToplevelInput {
                app_id: "chrome-agimnkijcaahngcdmfeangaknmldooml-Default",
                title: "Mail - Inbox",
            },
            ToplevelInput {
                app_id: "com.system76.CosmicTerm",
                title: "user@pop-os: ~",
            },
        ];
        let atspi = [AtspiCandidate {
            pid: Some(731_113),
            app_name: "chromium",
            title: "Inbox",
            exe_name: Some("chromium"),
        }];
        let mut chrome_main = proc_entry(
            731_113,
            100,
            "/usr/lib/chromium/chromium",
            b"/usr/lib/chromium/chromium\0--ozone-platform=wayland\0",
        );
        chrome_main.is_chromium_or_electron = true;
        let chrome_renderer = proc_entry(
            731_114,
            731_113,
            "/usr/lib/chromium/chromium",
            b"/usr/lib/chromium/chromium --type=renderer --lang=en-US\0",
        );
        let chrome_utility = proc_entry(
            731_115,
            731_113,
            "/usr/lib/chromium/chromium",
            b"/usr/lib/chromium/chromium\0--type=utility\0--utility-sub-type=network.mojom.NetworkService\0",
        );
        let term = with_cgroup(
            proc_entry(800_123, 100, "/usr/bin/cosmic-term", b"cosmic-term\0"),
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-COSMIC-com.system76.CosmicTerm-800123.scope",
        );
        let bash_in_term = with_cgroup(
            proc_entry(800_124, 800_123, "/usr/bin/bash", b"bash\0"),
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-COSMIC-com.system76.CosmicTerm-800123.scope",
        );
        let desktops = [desktop(
            "com.system76.CosmicTerm",
            "COSMIC Terminal",
            "cosmic-term",
            None,
        )];

        let res = correlate_toplevels(
            &toplevels,
            true,
            &atspi,
            &[],
            &[
                chrome_main,
                chrome_renderer,
                chrome_utility,
                term,
                bash_in_term,
            ],
            &desktops,
            &session(),
            true,
            no_env,
        );
        assert_eq!(
            res.matched,
            vec![
                Some(ToplevelMatch::Atspi(0)),
                Some(ToplevelMatch::Pid(800_123)),
            ]
        );
        assert_eq!(res.claimed_atspi, vec![true]);
    }

    #[test]
    fn resolves_no_at_bridge_gtk_app_via_desktop_entry_and_rejects_multiple_instances() {
        let toplevels = [ToplevelInput {
            app_id: "org.gnome.Calculator",
            title: "Calculator",
        }];
        let desktops = [desktop(
            "org.gnome.Calculator",
            "Calculator",
            "/usr/bin/gnome-calculator %U",
            None,
        )];
        let calc1 = proc_entry(501, 200, "/usr/bin/gnome-calculator", b"gnome-calculator\0");
        let res = correlate_toplevels(
            &toplevels,
            true,
            &[], // NO_AT_BRIDGE=1 -> empty AT-SPI
            &[],
            std::slice::from_ref(&calc1),
            &desktops,
            &session(),
            true,
            no_env,
        );
        assert_eq!(res.matched, vec![Some(ToplevelMatch::Pid(501))]);

        // Two live instances on the same display -> fail closed.
        let calc2 = proc_entry(502, 200, "/usr/bin/gnome-calculator", b"gnome-calculator\0");
        let ambig = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[calc1, calc2],
            &desktops,
            &session(),
            true,
            no_env,
        );
        assert_eq!(ambig.matched, vec![None]);
    }

    #[test]
    fn fails_closed_when_two_toplevels_share_app_id_without_atspi() {
        let toplevels = [
            ToplevelInput {
                app_id: "com.system76.CosmicTerm",
                title: "Window 1",
            },
            ToplevelInput {
                app_id: "com.system76.CosmicTerm",
                title: "Window 2",
            },
        ];
        let term = proc_entry(800, 100, "/usr/bin/cosmic-term", b"cosmic-term\0");
        let res = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[term],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(res.matched, vec![None, None]);
    }

    #[test]
    fn rejects_spoofed_comm_cross_uid_self_pid_and_incomplete_snapshot() {
        let toplevels = [ToplevelInput {
            app_id: "com.system76.CosmicTerm",
            title: "Terminal",
        }];
        // Attacker calling prctl(PR_SET_NAME, "cosmic-term") while exe is /tmp/evil.
        let mut spoofed = proc_entry(900, 100, "/tmp/evil", b"/tmp/evil\0");
        spoofed.comm = "cosmic-term".into();
        // Other user's real cosmic-term.
        let mut other_uid = proc_entry(901, 100, "/usr/bin/cosmic-term", b"cosmic-term\0");
        other_uid.uid = 1001;
        // Driver's own PID.
        let self_proc = proc_entry(10, 1, "/usr/bin/cosmic-term", b"cosmic-term\0");
        // Unreadable exe with matching comm.
        let unreadable_exe = ProcessCandidate {
            pid: 902,
            ppid: 100,
            uid: 1000,
            comm: "cosmic-term".into(),
            exe_name: None,
            exe_path: None,
            cmdline: b"cosmic-term\0".to_vec(),
            is_chromium_or_electron: false,
            systemd_unit: None,
        };

        let res = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[spoofed.clone(), other_uid, self_proc, unreadable_exe],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(res.matched, vec![None]);

        // Even with the real binary present, spoofed comm does not hijack or
        // cause ambiguity.
        let real = proc_entry(800, 100, "/usr/bin/cosmic-term", b"cosmic-term\0");
        let res_real = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[spoofed, real.clone()],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(res_real.matched, vec![Some(ToplevelMatch::Pid(800))]);

        // Incomplete compositor listing fails closed.
        let incomplete = correlate_toplevels(
            &toplevels,
            false,
            &[],
            &[],
            &[real],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(incomplete.matched, vec![None]);
    }

    #[test]
    fn isolates_nested_wayland_display_and_preserves_flatpak() {
        let toplevels = [ToplevelInput {
            app_id: "foot",
            title: "foot",
        }];
        let outer = proc_entry(100, 50, "/usr/bin/foot", b"foot\0");
        let inner = proc_entry(200, 60, "/usr/bin/foot", b"foot\0");
        let env_of = |pid| match pid {
            100 => Some(ProcessEnvHint {
                wayland_display: Some("wayland-0".into()),
                ..Default::default()
            }),
            200 => Some(ProcessEnvHint {
                wayland_display: Some("/run/user/1000/wayland-1".into()),
                ..Default::default()
            }),
            _ => None,
        };
        let res = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[outer.clone(), inner],
            &[],
            &session(),
            true,
            env_of,
        );
        assert_eq!(res.matched, vec![Some(ToplevelMatch::Pid(200))]);

        // Only outer display process running -> excluded, never misattributed.
        let only_outer = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[outer],
            &[],
            &session(),
            true,
            env_of,
        );
        assert_eq!(only_outer.matched, vec![None]);

        // Flatpak remaps host wayland-1 -> sandbox wayland-0 and runs under bwrap.
        let fp_toplevels = [ToplevelInput {
            app_id: "org.mozilla.firefox",
            title: "Mozilla Firefox",
        }];
        let cgroup = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.mozilla.firefox-55.scope";
        let bwrap = with_cgroup(proc_entry(300, 100, "/usr/bin/bwrap", b"bwrap\0"), cgroup);
        let proxy = with_cgroup(
            proc_entry(301, 300, "/usr/bin/xdg-dbus-proxy", b"xdg-dbus-proxy\0"),
            cgroup,
        );
        let ff = with_cgroup(
            proc_entry(302, 300, "/app/lib/firefox/firefox-bin", b"firefox\0"),
            cgroup,
        );
        let ff_child = with_cgroup(
            proc_entry(
                303,
                302,
                "/app/lib/firefox/firefox-bin",
                b"firefox\x00-contentproc\x00-childID\x001\x00",
            ),
            cgroup,
        );
        let fp_res = correlate_toplevels(
            &fp_toplevels,
            true,
            &[],
            &[],
            &[bwrap, proxy, ff, ff_child],
            &[],
            &session(),
            true,
            |_| {
                Some(ProcessEnvHint {
                    wayland_display: Some("wayland-0".into()),
                    ..Default::default()
                })
            },
        );
        assert_eq!(fp_res.matched, vec![Some(ToplevelMatch::Pid(302))]);
    }

    #[test]
    fn systemd_scope_excludes_orphaned_child_and_detects_second_instance_outside_scope() {
        let toplevels = [
            ToplevelInput {
                app_id: "com.system76.CosmicTerm",
                title: "Term",
            },
            ToplevelInput {
                app_id: "org.gnome.gedit",
                title: "gedit",
            },
        ];
        let scope = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-COSMIC-com.system76.CosmicTerm-1.scope";
        let term = with_cgroup(
            proc_entry(800, 100, "/usr/bin/cosmic-term", b"cosmic-term\0"),
            scope,
        );
        // Double-forked gedit reparented to systemd --user (PPID 100) while
        // remaining in cosmic-term's cgroup scope.
        let gedit = with_cgroup(proc_entry(801, 100, "/usr/bin/gedit", b"gedit\0"), scope);
        let res = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[term.clone(), gedit.clone()],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(
            res.matched,
            vec![Some(ToplevelMatch::Pid(800)), Some(ToplevelMatch::Pid(801)),]
        );

        // If cosmic-term exited leaving only orphaned gedit (and an unrelated
        // cosmic-term toplevel somehow existed), never attribute gedit to it.
        let desktops = [desktop("org.gnome.gedit", "gedit", "/usr/bin/gedit", None)];
        let orphan_only = correlate_toplevels(
            &[toplevels[0].clone()],
            true,
            &[],
            &[],
            &[gedit],
            &desktops,
            &session(),
            true,
            no_env,
        );
        assert_eq!(orphan_only.matched, vec![None]);

        // Second cosmic-term launched outside the systemd scope -> ambiguous.
        let term2 = proc_entry(802, 50, "/usr/bin/cosmic-term", b"cosmic-term\0");
        let two = correlate_toplevels(
            &[toplevels[0].clone()],
            true,
            &[],
            &[],
            &[term, term2],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(two.matched, vec![None]);
    }

    #[test]
    fn resolves_chromium_brands_electron_asar_python_script_and_nix_wrapped() {
        // Distinct Chrome vs Chromium binaries.
        let chrome = proc_entry(400, 100, "/opt/google/chrome/chrome", b"chrome\0");
        let chromium = proc_entry(401, 100, "/usr/lib/chromium/chromium", b"chromium\0");
        let both_res = correlate_toplevels(
            &[
                ToplevelInput {
                    app_id: "google-chrome",
                    title: "Chrome",
                },
                ToplevelInput {
                    app_id: "chromium",
                    title: "Chromium",
                },
            ],
            true,
            &[],
            &[],
            &[chrome.clone(), chromium.clone()],
            &[],
            &session(),
            true,
            no_env,
        );
        // Same Chromium/Chrome toplevel family shares group -> fails closed
        // when both are unattributed without AT-SPI.
        assert_eq!(both_res.matched, vec![None, None]);

        // Single Google Chrome toplevel picks /opt/google/chrome/chrome over
        // /usr/lib/chromium/chromium via exact brand tier.
        let chrome_only = correlate_toplevels(
            &[ToplevelInput {
                app_id: "google-chrome",
                title: "Chrome",
            }],
            true,
            &[],
            &[],
            &[chrome.clone(), chromium.clone()],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(chrome_only.matched, vec![Some(ToplevelMatch::Pid(400))]);

        // Generic `chrome-...` PWA with both Chrome and Chromium running -> ambiguous.
        let pwa_ambig = correlate_toplevels(
            &[ToplevelInput {
                app_id: "chrome-example.com__-Default",
                title: "Example",
            }],
            true,
            &[],
            &[],
            &[chrome, chromium],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(pwa_ambig.matched, vec![None]);

        // Shared Electron runtime with app.asar + helper process excluded.
        let electron_main = proc_entry(
            500,
            100,
            "/usr/lib/electron31/electron",
            b"/usr/lib/electron31/electron\0/usr/lib/obsidian/resources/app.asar\0",
        );
        let electron_gpu = proc_entry(
            501,
            500,
            "/usr/lib/electron31/electron",
            b"/usr/lib/electron31/electron\0--type=gpu-process\0",
        );
        let el_res = correlate_toplevels(
            &[ToplevelInput {
                app_id: "obsidian",
                title: "Vault - Obsidian",
            }],
            true,
            &[],
            &[],
            &[electron_main, electron_gpu],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(el_res.matched, vec![Some(ToplevelMatch::Pid(500))]);

        // Python GTK fixture: matches exact script name, ignores unrelated python3
        // and rejects bare `python3` app_id.
        let py_gtk = proc_entry(
            600,
            100,
            "/usr/bin/python3.12",
            b"python3\0/tmp/gtk_fixture.py\0",
        );
        let py_other = proc_entry(
            601,
            100,
            "/usr/bin/python3.12",
            b"python3\0-m\0http.server\0",
        );
        let py_res = correlate_toplevels(
            &[
                ToplevelInput {
                    app_id: "gtk_fixture.py",
                    title: "Fixture",
                },
                ToplevelInput {
                    app_id: "python3",
                    title: "Bare",
                },
            ],
            true,
            &[],
            &[],
            &[py_gtk, py_other],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(py_res.matched, vec![Some(ToplevelMatch::Pid(600)), None]);

        // NixOS-wrapped binary + deleted suffix.
        let nix = proc_entry(
            700,
            100,
            "/nix/store/abc-foot/bin/.foot-wrapped (deleted)",
            b"foot\0",
        );
        let nix_res = correlate_toplevels(
            &[ToplevelInput {
                app_id: "foot",
                title: "foot",
            }],
            true,
            &[],
            &[],
            &[nix],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(nix_res.matched, vec![Some(ToplevelMatch::Pid(700))]);
    }

    #[test]
    fn resolves_packaged_electron_and_skips_utility_helpers() {
        let mut code_main = proc_entry(
            610,
            100,
            "/usr/share/code/code",
            b"/usr/share/code/code\0--ozone-platform=wayland\0",
        );
        code_main.is_chromium_or_electron = true;
        let code_utility = proc_entry(
            611,
            610,
            "/usr/share/code/code",
            b"/usr/share/code/code --type=utility --utility-sub-type=node.mojom.NodeService\0",
        );
        let res = correlate_toplevels(
            &[ToplevelInput {
                app_id: "Code",
                title: "main.rs - Visual Studio Code",
            }],
            true,
            &[],
            &[],
            &[code_main, code_utility],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(res.matched, vec![Some(ToplevelMatch::Pid(610))]);
    }

    #[test]
    fn resolves_unique_xwayland_window_and_refuses_ambiguous_or_wrong_display() {
        let toplevels = [ToplevelInput {
            app_id: "XTerm",
            title: "user@host: ~",
        }];
        let xterm = proc_entry(710, 100, "/usr/bin/xterm", b"xterm\0");
        let x11 = [X11Candidate {
            pid: Some(710),
            app_name: "xterm",
            title: "user@host: ~",
        }];
        let res = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &x11,
            std::slice::from_ref(&xterm),
            &[],
            &session(),
            true,
            |_| {
                Some(ProcessEnvHint {
                    display: Some(":1.0".into()),
                    ..Default::default()
                })
            },
        );
        assert_eq!(res.matched, vec![Some(ToplevelMatch::Pid(710))]);

        // Different X11 DISPLAY (e.g. unrelated Xvfb :99) -> refused by XWayland step,
        // and different WAYLAND_DISPLAY -> refused by Step 4 too.
        let wrong_disp = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &x11,
            &[xterm],
            &[],
            &session(),
            true,
            |_| {
                Some(ProcessEnvHint {
                    wayland_display: Some("wayland-0".into()),
                    display: Some(":99".into()),
                    ..Default::default()
                })
            },
        );
        assert_eq!(wrong_disp.matched, vec![None]);
    }

    #[test]
    fn capture_ownership_verification_fails_closed_for_unproven_and_mismatched_pids() {
        let xid = (1u64 << 48) | 0xF000_0000;
        assert!(verify_capture_ownership(800, xid, PidOwnership::Verified).is_ok());

        let zero = verify_capture_ownership(0, xid, PidOwnership::Verified).unwrap_err();
        assert!(zero.to_string().contains("nonzero target pid"), "{zero}");

        let wrong = verify_capture_ownership(
            801,
            xid,
            PidOwnership::Mismatch {
                owner_pid: Some(800),
            },
        )
        .unwrap_err();
        assert!(
            wrong
                .to_string()
                .contains("belongs to pid 800, not pid 801"),
            "{wrong}"
        );

        let stale = verify_capture_ownership(800, xid, PidOwnership::Mismatch { owner_pid: None })
            .unwrap_err();
        assert!(
            stale.to_string().contains("not owned by live pid 800"),
            "{stale}"
        );

        let unknown = verify_capture_ownership(800, xid, PidOwnership::Unknown).unwrap_err();
        assert!(
            unknown
                .to_string()
                .contains("ext-foreign-toplevel-list-v1 omits client PIDs"),
            "{unknown}"
        );

        let msg = unattributed_toplevel_message(800, xid);
        assert!(msg.contains("ext-foreign-toplevel-list-v1"));
        assert!(msg.contains("Refusing to guess"));
    }

    #[test]
    fn normalized_atspi_pairs_reverse_dns_and_rejects_repeated_title_collision() {
        let toplevels = [
            ToplevelInput {
                app_id: "org.gnome.TextEditor",
                title: "notes.txt",
            },
            ToplevelInput {
                app_id: "google-chrome",
                title: "Docs - Google Chrome",
            },
        ];
        let atspi = [
            AtspiCandidate {
                pid: Some(201),
                app_name: "gnome-text-editor",
                title: "Unsaved",
                exe_name: Some("gnome-text-editor"),
            },
            AtspiCandidate {
                pid: Some(202),
                app_name: "Google Chrome",
                title: "Docs - Google Chrome - Work",
                exe_name: Some("chrome"),
            },
        ];
        let desktops = [desktop(
            "org.gnome.TextEditor",
            "Text Editor",
            "/usr/bin/gnome-text-editor %U",
            None,
        )];
        let procs = [
            proc_entry(
                201,
                100,
                "/usr/bin/gnome-text-editor",
                b"gnome-text-editor\0",
            ),
            proc_entry(202, 100, "/opt/google/chrome/chrome", b"chrome\0"),
        ];
        let res = correlate_toplevels(
            &toplevels,
            true,
            &atspi,
            &[],
            &procs,
            &desktops,
            &session(),
            true,
            no_env,
        );
        assert_eq!(
            res.matched,
            vec![Some(ToplevelMatch::Atspi(0)), Some(ToplevelMatch::Atspi(1))]
        );
        assert_eq!(res.claimed_atspi, vec![true, true]);

        // Repeated title across two native toplevels blocks Step 2b even when
        // one app_id's last segment matches the AT-SPI app_name (use an exe
        // name that does not independently match Step 4b so this isolates 2b).
        let dup_proc = proc_entry(301, 100, "/usr/bin/custom-runner", b"custom-runner\0");
        let dup_title = correlate_toplevels(
            &[
                ToplevelInput {
                    app_id: "org.first",
                    title: "Document",
                },
                ToplevelInput {
                    app_id: "org.second",
                    title: "Document",
                },
            ],
            true,
            &[AtspiCandidate {
                pid: Some(301),
                app_name: "first",
                title: "Document",
                exe_name: None,
            }],
            &[],
            &[dup_proc],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(dup_title.matched, vec![None, None]);
    }

    #[test]
    fn step4_prevents_conflicting_display_from_shadowing_lower_tier_and_rejects_generic_segments() {
        // Generic `/usr/bin/chrome` on wayland-0 must not shadow
        // `/opt/google/chrome/chrome` on wayland-1 for `app_id = "chrome"`.
        let outer = proc_entry(100, 50, "/usr/bin/chrome", b"chrome\0");
        let inner = proc_entry(200, 60, "/opt/google/chrome/chrome", b"chrome\0");
        let res = correlate_toplevels(
            &[ToplevelInput {
                app_id: "chrome",
                title: "New Tab",
            }],
            true,
            &[],
            &[],
            &[outer, inner],
            &[],
            &session(),
            true,
            |pid| {
                Some(ProcessEnvHint {
                    wayland_display: Some(if pid == 100 {
                        "wayland-0".into()
                    } else {
                        "wayland-1".into()
                    }),
                    ..Default::default()
                })
            },
        );
        assert_eq!(res.matched, vec![Some(ToplevelMatch::Pid(200))]);

        // Generic reverse-DNS last segments (`app`, `client`, `test`) do not
        // match unrelated binaries without a matching desktop entry or scope.
        let generic_bin = proc_entry(300, 50, "/usr/bin/client", b"client\0");
        let generic_res = correlate_toplevels(
            &[ToplevelInput {
                app_id: "org.example.client",
                title: "Client",
            }],
            true,
            &[],
            &[],
            &[generic_bin],
            &[],
            &session(),
            true,
            no_env,
        );
        assert_eq!(generic_res.matched, vec![None]);
    }

    #[test]
    fn h1_systemd_scope_requires_readable_exe_and_corroboration() {
        let scope = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-COSMIC-com.system76.CosmicTerm-42.scope";
        let toplevels = [ToplevelInput {
            app_id: "com.system76.CosmicTerm",
            title: "Terminal",
        }];
        let desktops = [desktop(
            "com.system76.CosmicTerm",
            "COSMIC Terminal",
            "/usr/bin/cosmic-term",
            None,
        )];

        // Unreadable exe_name even with matching comm inside the scope -> fail closed.
        let unreadable = with_cgroup(
            ProcessCandidate {
                pid: 801,
                ppid: 100,
                uid: 1000,
                comm: "cosmic-term".into(),
                exe_name: None,
                exe_path: None,
                cmdline: b"cosmic-term\0".to_vec(),
                is_chromium_or_electron: false,
                systemd_unit: None,
            },
            scope,
        );
        // Uncorroborated orphan binary inside the scope (not even listed in desktops).
        let orphan = with_cgroup(
            proc_entry(802, 100, "/usr/bin/sleep", b"sleep\x0099\0"),
            scope,
        );
        // Bare shell or generic interpreter inside the scope.
        let shell = with_cgroup(proc_entry(803, 100, "/usr/bin/bash", b"bash\0"), scope);
        let py = with_cgroup(
            proc_entry(804, 100, "/usr/bin/python3", b"python3\0-m\0http.server\0"),
            scope,
        );

        for candidate in [unreadable.clone(), orphan.clone(), shell, py] {
            let res = correlate_toplevels(
                &toplevels,
                true,
                &[],
                &[],
                &[candidate],
                &desktops,
                &session(),
                true,
                no_env,
            );
            assert_eq!(res.matched, vec![None]);
        }

        // Corroborated executable alongside uncorroborated orphan still resolves.
        let real = with_cgroup(
            proc_entry(805, 100, "/usr/bin/cosmic-term", b"cosmic-term\0"),
            scope,
        );
        let res = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[unreadable, orphan, real],
            &desktops,
            &session(),
            true,
            no_env,
        );
        assert_eq!(res.matched, vec![Some(ToplevelMatch::Pid(805))]);
    }

    #[test]
    fn h2_flatpak_env_compat_is_cgroup_gated_never_explicit_and_rejects_nested_outer() {
        // Spoofing FLATPAK_ID / container=flatpak in environ must NOT bypass
        // WAYLAND_DISPLAY isolation when the process is not in a Flatpak cgroup.
        let spoofed_env = parse_environ_hint(
            b"WAYLAND_DISPLAY=wayland-0\0FLATPAK_ID=org.mozilla.firefox\0container=flatpak\0",
            900,
        );
        let non_fp = proc_entry(900, 100, "/usr/bin/firefox", b"firefox\0");
        assert_eq!(
            check_env_compat(&non_fp, Some(&spoofed_env), &session(), false),
            EnvCompat::Conflict
        );

        // Verified Flatpak cgroup on remapped wayland-0 returns Compatible
        // (never ExplicitMatch), even when session is also wayland-0.
        let fp_cgroup = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.mozilla.firefox-55.scope";
        let fp_proc = with_cgroup(
            proc_entry(901, 300, "/app/lib/firefox/firefox-bin", b"firefox\0"),
            fp_cgroup,
        );
        let fp_env = ProcessEnvHint {
            wayland_display: Some("wayland-0".into()),
            ..Default::default()
        };
        assert_eq!(
            check_env_compat(&fp_proc, Some(&fp_env), &session(), false),
            EnvCompat::Compatible
        );
        let default_session = SessionContext {
            wayland_display: Some("wayland-0"),
            ..session()
        };
        assert_eq!(
            check_env_compat(&fp_proc, Some(&fp_env), &default_session, false),
            EnvCompat::Compatible
        );
        // Unreadable environ returns Compatible without panicking (L7).
        assert_eq!(
            check_env_compat(&fp_proc, None, &session(), false),
            EnvCompat::Compatible
        );
        // Non-remapped conflicting display (e.g. wayland-2) is still a Conflict.
        let fp_other_disp = ProcessEnvHint {
            wayland_display: Some("wayland-2".into()),
            ..Default::default()
        };
        assert_eq!(
            check_env_compat(&fp_proc, Some(&fp_other_disp), &session(), false),
            EnvCompat::Conflict
        );

        // Flatpak must not outrank a headless/unset-env native match via
        // ExplicitMatch in `filter_by_session_env`.
        let native_no_env = proc_entry(902, 100, "/usr/bin/firefox", b"firefox\0");
        let mut cache = HashMap::new();
        let kept = filter_by_session_env(
            vec![&fp_proc, &native_no_env],
            &session(),
            &mut cache,
            &mut |pid| {
                if pid == 901 {
                    Some(fp_env.clone())
                } else {
                    Some(ProcessEnvHint::default())
                }
            },
        );
        assert_eq!(kept.len(), 2);

        // When a nested non-default WAYLAND_DISPLAY coexists with an outer
        // Wayland session, fail closed rather than matching an outer Flatpak.
        let nested_session = SessionContext {
            has_other_wayland_session: true,
            ..session()
        };
        assert_eq!(
            check_env_compat(&fp_proc, Some(&fp_env), &nested_session, false),
            EnvCompat::Conflict
        );
        let res = correlate_toplevels(
            &[ToplevelInput {
                app_id: "org.mozilla.firefox",
                title: "Mozilla Firefox",
            }],
            true,
            &[],
            &[],
            &[fp_proc],
            &[],
            &nested_session,
            true,
            |_| Some(fp_env.clone()),
        );
        assert_eq!(res.matched, vec![None]);
    }

    #[test]
    fn h3_step2_atspi_requires_live_same_uid_process_and_compatible_display() {
        let toplevels = [
            ToplevelInput {
                app_id: "chrome-agimnkijcaahngcdmfeangaknmldooml-Default",
                title: "Mail - Inbox",
            },
            ToplevelInput {
                app_id: "org.gnome.TextEditor",
                title: "notes.txt",
            },
        ];
        let desktops = [desktop(
            "org.gnome.TextEditor",
            "Text Editor",
            "/usr/bin/gnome-text-editor %U",
            None,
        )];
        let atspi = [
            AtspiCandidate {
                pid: Some(401),
                app_name: "chromium",
                title: "Inbox",
                exe_name: Some("chromium"),
            },
            AtspiCandidate {
                pid: Some(402),
                app_name: "gnome-text-editor",
                title: "Unsaved",
                exe_name: Some("gnome-text-editor"),
            },
        ];
        let mut outer_chrome = proc_entry(401, 100, "/usr/lib/chromium/chromium", b"chromium\0");
        outer_chrome.is_chromium_or_electron = true;
        let outer_editor = proc_entry(402, 100, "/usr/bin/gnome-text-editor", b"editor\0");

        // Outer-session (wayland-0) AT-SPI windows must not bind in wayland-1.
        let outer_env = |_: u32| {
            Some(ProcessEnvHint {
                wayland_display: Some("wayland-0".into()),
                ..Default::default()
            })
        };
        let blocked = correlate_toplevels(
            &toplevels,
            true,
            &atspi,
            &[],
            &[outer_chrome.clone(), outer_editor.clone()],
            &desktops,
            &session(),
            true,
            outer_env,
        );
        assert_eq!(blocked.matched, vec![None, None]);

        // Missing or wrong-UID or self PIDs are also refused in Step 2.
        let mut other_uid = outer_chrome.clone();
        other_uid.uid = 1001;
        let missing = correlate_toplevels(
            &toplevels,
            true,
            &atspi,
            &[],
            &[other_uid],
            &desktops,
            &session(),
            true,
            no_env,
        );
        assert_eq!(missing.matched, vec![None, None]);

        // When an inner-session (wayland-1) AT-SPI window also exists, outer
        // conflicts are ignored and the in-session window wins cleanly.
        let mut inner_chrome = proc_entry(501, 100, "/usr/lib/chromium/chromium", b"chromium\0");
        inner_chrome.is_chromium_or_electron = true;
        let inner_editor = proc_entry(502, 100, "/usr/bin/gnome-text-editor", b"editor\0");
        let atspi_both = [
            atspi[0].clone(),
            atspi[1].clone(),
            AtspiCandidate {
                pid: Some(501),
                app_name: "chromium",
                title: "Inbox",
                exe_name: Some("chromium"),
            },
            AtspiCandidate {
                pid: Some(502),
                app_name: "gnome-text-editor",
                title: "Unsaved",
                exe_name: Some("gnome-text-editor"),
            },
        ];
        let matched = correlate_toplevels(
            &toplevels,
            true,
            &atspi_both,
            &[],
            &[outer_chrome, outer_editor, inner_chrome, inner_editor],
            &desktops,
            &session(),
            true,
            |pid| {
                Some(ProcessEnvHint {
                    wayland_display: Some(if pid < 500 {
                        "wayland-0".into()
                    } else {
                        "wayland-1".into()
                    }),
                    ..Default::default()
                })
            },
        );
        assert_eq!(
            matched.matched,
            vec![Some(ToplevelMatch::Atspi(2)), Some(ToplevelMatch::Atspi(3))]
        );
    }

    #[test]
    fn h4_exact_exec_path_outranks_basename_and_socket_fd_is_checked_lazily() {
        let toplevels = [ToplevelInput {
            app_id: "org.gnome.Calculator",
            title: "Calculator",
        }];
        let desktops = [desktop(
            "org.gnome.Calculator",
            "Calculator",
            "/usr/local/../bin//gnome-calculator %U",
            None,
        )];
        assert_eq!(
            desktops[0].exec.exec_path.as_deref(),
            Some("/usr/bin/gnome-calculator")
        );

        let real = proc_entry(601, 100, "/usr/bin/gnome-calculator", b"gnome-calculator\0");
        let decoy = proc_entry(602, 100, "/tmp/gnome-calculator", b"gnome-calculator\0");
        let unrelated = proc_entry(603, 100, "/usr/bin/unrelated", b"unrelated\0");

        // Exact normalized exe_path (Tier 0) beats basename-only `/tmp/...` (Tier 1),
        // and `has_socket_fd` is only queried for the matched candidate (601).
        let exact = match_atspi_exact(&toplevels, &[], true);
        let mut probed_fds = Vec::new();
        let res = correlate_unmatched(
            &toplevels,
            true,
            &[],
            &[],
            &[decoy.clone(), real.clone(), unrelated.clone()],
            &desktops,
            &session(),
            exact,
            no_env,
            |pid| {
                probed_fds.push(pid);
                pid == 601 || pid == 602
            },
        );
        assert_eq!(res.matched, vec![Some(ToplevelMatch::Pid(601))]);
        assert_eq!(probed_fds, vec![601]);

        // Plain CLI tool with no socket fds fails closed, and does NOT let a
        // lower-tier `/tmp/<basename>` with a socket fd steal the match.
        let exact = match_atspi_exact(&toplevels, &[], true);
        let cli_only = correlate_unmatched(
            &toplevels,
            true,
            &[],
            &[],
            &[real.clone(), decoy, unrelated],
            &desktops,
            &session(),
            exact,
            no_env,
            |pid| pid == 602,
        );
        assert_eq!(cli_only.matched, vec![None]);

        // Two same-path binaries where only one holds a socket fd picks the GUI one.
        let real_cli = proc_entry(604, 100, "/usr/bin/gnome-calculator", b"gnome-calculator\0");
        let exact = match_atspi_exact(&toplevels, &[], true);
        let gui_vs_cli = correlate_unmatched(
            &toplevels,
            true,
            &[],
            &[],
            &[real, real_cli],
            &desktops,
            &session(),
            exact,
            no_env,
            |pid| pid == 601,
        );
        assert_eq!(gui_vs_cli.matched, vec![Some(ToplevelMatch::Pid(601))]);

        // Inside a systemd scope (Step 4a), exact exe_path also strictly outranks
        // a basename-only `/tmp/<basename>` binary running inside or outside.
        let scope = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-COSMIC-org.gnome.Calculator-1.scope";
        let scoped_real = with_cgroup(
            proc_entry(605, 100, "/usr/bin/gnome-calculator", b"gnome-calculator\0"),
            scope,
        );
        let outside_decoy = proc_entry(606, 100, "/tmp/gnome-calculator", b"gnome-calculator\0");
        let scoped_res = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[scoped_real, outside_decoy],
            &desktops,
            &session(),
            true,
            no_env,
        );
        assert_eq!(scoped_res.matched, vec![Some(ToplevelMatch::Pid(605))]);
    }

    #[test]
    fn m2_umbriel_ownership_fails_closed_when_missing_or_recycled() {
        // Missing from single snapshot -> Mismatch { owner_pid: None }.
        assert_eq!(
            umbriel_window_pid_ownership(500, None, Some(42), |_| Some(42), |_| true),
            PidOwnership::Mismatch { owner_pid: None }
        );
        // Live matching PID with no prior recorded instance -> Verified.
        assert_eq!(
            umbriel_window_pid_ownership(500, Some(500), None, |_| Some(42), |_| true),
            PidOwnership::Verified
        );
        // Live matching PID with matching recorded instance -> Verified.
        assert_eq!(
            umbriel_window_pid_ownership(500, Some(500), Some(42), |_| Some(42), |_| true),
            PidOwnership::Verified
        );
        // Recycled PID (different start-time instance ID) -> Mismatch { owner_pid: None }.
        assert_eq!(
            umbriel_window_pid_ownership(500, Some(500), Some(42), |_| Some(99), |_| true),
            PidOwnership::Mismatch { owner_pid: None }
        );
        // Dead / zombie matching PID -> Mismatch { owner_pid: None }.
        assert_eq!(
            umbriel_window_pid_ownership(500, Some(500), Some(42), |_| Some(42), |_| false),
            PidOwnership::Mismatch { owner_pid: None }
        );
        // Different live owner -> Mismatch { owner_pid: Some(other) }.
        assert_eq!(
            umbriel_window_pid_ownership(500, Some(600), None, |_| Some(77), |p| p == 600),
            PidOwnership::Mismatch {
                owner_pid: Some(600),
            }
        );
        // Different dead owner -> Mismatch { owner_pid: None }.
        assert_eq!(
            umbriel_window_pid_ownership(500, Some(600), None, |_| None, |_| false),
            PidOwnership::Mismatch { owner_pid: None }
        );
        // Zero PID -> Mismatch { owner_pid: None }.
        assert_eq!(
            umbriel_window_pid_ownership(0, Some(0), None, |_| Some(1), |_| true),
            PidOwnership::Mismatch { owner_pid: None }
        );
    }

    #[test]
    fn m3_systemd_unit_suffix_version_and_ancestor_fallback() {
        let uid = 1000;

        // Scope without a random suffix keeps `com.system76.CosmicTerm`.
        let no_rand = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-cosmic-com.system76.CosmicTerm.scope",
            uid,
        )
        .unwrap();
        assert_eq!(no_rand.app_id, "com.system76.CosmicTerm");

        // Hex random suffix is stripped.
        let hex_rand = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-cosmic-foot-deadbeef.scope",
            uid,
        )
        .unwrap();
        assert_eq!(hex_rand.app_id, "foot");

        // Numeric version segment is NOT treated as a reverse-DNS app ID.
        let gimp = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gimp-2.10-1234.scope",
            uid,
        )
        .unwrap();
        assert_eq!(gimp.app_id, "gimp-2.10");

        // Unknown launcher with genuine reverse-DNS ID (alphabetic segments) still splits.
        let rdns = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-customlauncher-org.example.App-42.scope",
            uid,
        )
        .unwrap();
        assert_eq!(rdns.app_id, "org.example.App");

        // Malformed inner component continues to ancestor cgroup unit.
        let ancestor = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-COSMIC-com.system76.CosmicTerm-42.scope/app-bad--inner.scope",
            uid,
        )
        .unwrap();
        assert_eq!(ancestor.app_id, "com.system76.CosmicTerm");
        assert!(ancestor
            .unit_path
            .ends_with("app-COSMIC-com.system76.CosmicTerm-42.scope"));

        let snap_ancestor = parse_systemd_app_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/snap.firefox.firefox-550e8400-e29b-41d4-a716-446655440000.scope/snap.malformed.scope",
            uid,
        )
        .unwrap();
        assert_eq!(snap_ancestor.app_id, "firefox_firefox");
    }

    #[test]
    fn m4_update_listed_window_registry_evicts_stale_owner_when_pid_is_none() {
        let mut reg = HashMap::new();
        update_listed_window_registry(&mut reg, 100, Some(10), |_| Some(1000));
        update_listed_window_registry(&mut reg, 200, Some(10), |_| Some(1000));
        assert_eq!(reg.get(&(10, 100)), Some(&1000));

        // Re-binding xid 100 to pid 20 replaces (10, 100).
        update_listed_window_registry(&mut reg, 100, Some(20), |_| Some(2000));
        assert!(!reg.contains_key(&(10, 100)));
        assert_eq!(reg.get(&(20, 100)), Some(&2000));

        // Reporting xid 100 with pid=None evicts (20, 100) without touching xid 200.
        update_listed_window_registry(&mut reg, 100, None, |_| Some(9999));
        assert!(!reg.contains_key(&(20, 100)));
        assert_eq!(reg.get(&(10, 200)), Some(&1000));
    }

    #[test]
    fn m5_gio_launched_desktop_file_cannot_promote_uncorroborated_or_cross_unit_root() {
        let scope1 = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-COSMIC-com.system76.CosmicTerm-1.scope";
        let scope2 = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-COSMIC-com.system76.CosmicTerm-2.scope";
        let toplevels = [ToplevelInput {
            app_id: "com.system76.CosmicTerm",
            title: "Terminal",
        }];
        let desktops = [desktop(
            "com.system76.CosmicTerm",
            "COSMIC Terminal",
            "/usr/bin/cosmic-term",
            None,
        )];
        let gio_env = Some(ProcessEnvHint {
            gio_desktop_id: Some("com.system76.CosmicTerm".into()),
            ..Default::default()
        });

        // Uncorroborated process spoofing GIO_LAUNCHED_DESKTOP_FILE cannot win.
        let evil1 = with_cgroup(proc_entry(701, 100, "/tmp/evil1", b"evil1\0"), scope1);
        let evil2 = with_cgroup(proc_entry(702, 100, "/tmp/evil2", b"evil2\0"), scope1);
        let uncorr = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[evil1.clone(), evil2],
            &desktops,
            &session(),
            true,
            |pid| (pid == 701).then(|| gio_env.clone()).flatten(),
        );
        assert_eq!(uncorr.matched, vec![None]);

        // Uncorroborated spoofer alongside a real corroborated binary loses to the real binary.
        let real1 = with_cgroup(
            proc_entry(710, 100, "/usr/bin/cosmic-term", b"cosmic-term\0"),
            scope1,
        );
        let vs_real = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[evil1, real1.clone()],
            &desktops,
            &session(),
            true,
            |pid| (pid == 701).then(|| gio_env.clone()).flatten(),
        );
        assert_eq!(vs_real.matched, vec![Some(ToplevelMatch::Pid(710))]);

        // Two corroborated roots in the SAME scope: GIO_LAUNCHED_DESKTOP_FILE breaks the tie.
        let real2_same = with_cgroup(
            proc_entry(711, 100, "/usr/bin/cosmic-term", b"cosmic-term\0"),
            scope1,
        );
        let same_unit = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[real1.clone(), real2_same],
            &desktops,
            &session(),
            true,
            |pid| (pid == 711).then(|| gio_env.clone()).flatten(),
        );
        assert_eq!(same_unit.matched, vec![Some(ToplevelMatch::Pid(711))]);

        // Two corroborated roots in DIFFERENT scopes stay fail-closed even with GIO hint.
        let real2_other = with_cgroup(
            proc_entry(712, 100, "/usr/bin/cosmic-term", b"cosmic-term\0"),
            scope2,
        );
        let diff_unit = correlate_toplevels(
            &toplevels,
            true,
            &[],
            &[],
            &[real1, real2_other],
            &desktops,
            &session(),
            true,
            |pid| (pid == 712).then(|| gio_env.clone()).flatten(),
        );
        assert_eq!(diff_unit.matched, vec![None]);
    }

    #[test]
    fn l1_and_l2_chrome_brand_gating_and_empty_app_id_siblings() {
        // L1: non-PWA `chrome-*` IDs are not misclassified as Chromium.
        assert_eq!(chromium_brand_from_app_id("chrome-gnome-shell"), None);
        assert_eq!(chromium_brand_from_app_id("chrome-remote-desktop"), None);
        assert_eq!(chromium_brand_from_app_id("crx_"), None);
        assert_eq!(
            chromium_brand_from_app_id("chrome"),
            Some(ChromiumBrand::ChromeOrChromium)
        );
        assert_eq!(
            chromium_brand_from_app_id("chrome-beta"),
            Some(ChromiumBrand::ChromeOrChromium)
        );
        assert_eq!(
            chromium_brand_from_app_id("chrome-agimnkijcaahngcdmfeangaknmldooml-Default"),
            Some(ChromiumBrand::ChromeOrChromium)
        );
        assert_eq!(
            chromium_brand_from_app_id("chrome-example.com__-Default"),
            Some(ChromiumBrand::ChromeOrChromium)
        );
        assert_eq!(
            chromium_brand_from_app_id("crx_agimnkijcaahngcdmfeangaknmldooml"),
            Some(ChromiumBrand::ChromeOrChromium)
        );

        // L2: an empty-`app_id` sibling toplevel blocks Steps 2b and 4 conservatively.
        let editor = proc_entry(810, 100, "/usr/bin/gnome-text-editor", b"editor\0");
        let desktops = [desktop(
            "org.gnome.TextEditor",
            "Text Editor",
            "/usr/bin/gnome-text-editor %U",
            None,
        )];
        let res = correlate_toplevels(
            &[
                ToplevelInput {
                    app_id: "org.gnome.TextEditor",
                    title: "notes.txt",
                },
                ToplevelInput {
                    app_id: "",
                    title: "Untitled",
                },
            ],
            true,
            &[AtspiCandidate {
                pid: Some(810),
                app_name: "gnome-text-editor",
                title: "Different",
                exe_name: Some("gnome-text-editor"),
            }],
            &[],
            &[editor],
            &desktops,
            &session(),
            true,
            no_env,
        );
        assert_eq!(res.matched, vec![None, None]);
    }
}
