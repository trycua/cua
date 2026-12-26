// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which D-Bus screensaver or `logind` session speaks for this Linux session,
//! and what their answers say about its lock. The admission rules and refusals
//! are [`cua_driver_core::screen_lock`].
//!
//! Kept free of D-Bus, X11, and `/proc` I/O so the ordering, matching and
//! classification are unit-tested on every host, not only on Linux.

use cua_driver_core::screen_lock::LockState;

/// A well-known session D-Bus screensaver endpoint exposing `GetActive() -> b`
/// on an interface matching `service`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScreenSaverService {
    pub service: &'static str,
    pub path: &'static str,
}

const GNOME: ScreenSaverService = ScreenSaverService {
    service: "org.gnome.ScreenSaver",
    path: "/org/gnome/ScreenSaver",
};
const FREEDESKTOP: ScreenSaverService = ScreenSaverService {
    service: "org.freedesktop.ScreenSaver",
    path: "/org/freedesktop/ScreenSaver",
};
const CINNAMON: ScreenSaverService = ScreenSaverService {
    service: "org.cinnamon.ScreenSaver",
    path: "/org/cinnamon/ScreenSaver",
};
const MATE: ScreenSaverService = ScreenSaverService {
    service: "org.mate.ScreenSaver",
    path: "/org/mate/ScreenSaver",
};
const XFCE: ScreenSaverService = ScreenSaverService {
    service: "org.xfce.ScreenSaver",
    path: "/org/xfce/ScreenSaver",
};

const ALL_SERVICES: [ScreenSaverService; 5] = [GNOME, FREEDESKTOP, CINNAMON, MATE, XFCE];

/// Return every supported screensaver service in priority order, starting with
/// services hinted by `XDG_CURRENT_DESKTOP` / `XDG_SESSION_DESKTOP` /
/// `DESKTOP_SESSION` and always including the remaining endpoints so missing or
/// stripped desktop variables still probe `org.gnome.ScreenSaver` and peers.
pub(crate) fn candidate_services(desktop_vars: &[Option<&str>]) -> Vec<ScreenSaverService> {
    let mut ordered = Vec::with_capacity(ALL_SERVICES.len());
    let mut push_unique = |svc: ScreenSaverService| {
        if !ordered.contains(&svc) {
            ordered.push(svc);
        }
    };
    for raw in desktop_vars.iter().flatten() {
        for token in raw.split([':', ';', ',']).map(str::trim) {
            if token.is_empty() {
                continue;
            }
            let lower = token.to_ascii_lowercase();
            if lower.contains("gnome")
                || lower == "unity"
                || lower.contains("budgie")
                || lower == "pantheon"
            {
                push_unique(GNOME);
            } else if lower.contains("cinnamon") {
                push_unique(CINNAMON);
            } else if lower == "mate" {
                push_unique(MATE);
            } else if lower.contains("xfce") {
                push_unique(XFCE);
            } else if lower == "kde" || lower.contains("plasma") || lower == "lxqt" {
                push_unique(FREEDESKTOP);
            }
        }
    }
    for svc in ALL_SERVICES {
        push_unique(svc);
    }
    ordered
}

/// Normalize an X11 `DISPLAY` specification by trimming whitespace and dropping
/// a trailing numeric `.screen` suffix after the last `:` (`:0.0` -> `:0`,
/// `localhost:10.0` -> `localhost:10`). Returns `None` for empty strings.
pub(crate) fn normalize_x11_display(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Some(colon) = trimmed.rfind(':') else {
        return Some(trimmed.to_owned());
    };
    let after_colon = &trimmed[colon + 1..];
    if let Some((display_num, screen_num)) = after_colon.rsplit_once('.') {
        if !display_num.is_empty()
            && !screen_num.is_empty()
            && display_num.bytes().all(|b| b.is_ascii_digit())
            && screen_num.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("{}:{display_num}", &trimmed[..colon]));
        }
    }
    Some(trimmed.to_owned())
}

/// Extract a non-empty UTF-8 variable value from a NUL-separated Linux
/// `/proc/<pid>/environ` blob.
pub(crate) fn env_var_from_environ(environ: &[u8], key: &[u8]) -> Option<String> {
    for entry in environ.split(|&byte| byte == 0) {
        let Some(rest) = entry.strip_prefix(key) else {
            continue;
        };
        let Some(value) = rest.strip_prefix(b"=") else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(value) else {
            continue;
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

/// Identity of the driver process requesting lock-state admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CallerIdentity {
    pub uid: u32,
    pub logind_session: Option<String>,
    pub display: Option<String>,
    pub wayland_display: Option<String>,
    pub xdg_session_id: Option<String>,
    pub is_x11: bool,
}

impl CallerIdentity {
    /// Whether X11 display comparison alone determines whether an owner matches
    /// this caller (allowing the probe to skip a `logind` lookup for the owner).
    pub(crate) fn has_definite_x11_display_decision(&self, owner_display: Option<&str>) -> bool {
        self.is_x11
            && self
                .display
                .as_deref()
                .and_then(normalize_x11_display)
                .is_some()
            && owner_display.and_then(normalize_x11_display).is_some()
    }
}

/// Identity of the D-Bus connection owning a screensaver well-known name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnerIdentity {
    pub uid: Option<u32>,
    pub logind_session: Option<String>,
    pub display: Option<String>,
    pub wayland_display: Option<String>,
    pub session_type: Option<String>,
}

/// Whether a screensaver bus owner belongs to the caller's graphical session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnerMatch {
    Match,
    OtherSession,
    DifferentUser,
}

/// Decide whether a screensaver owner on the session bus governs the caller's
/// session.
///
/// Modern desktops (including GNOME under systemd user sessions) often run
/// `gnome-shell` inside `user@<uid>.service`, where `logind`'s `GetSessionByPID`
/// returns no session, and out-of-session callers (SSH, systemd units) may run
/// in a different logind session while targeting the same `DISPLAY`. Conversely,
/// a headless `Xvfb` launched on `:99` from inside (or beside) a locked `:0`
/// session must never inherit `:0`'s lock.
pub(crate) fn owner_matches_caller(caller: &CallerIdentity, owner: &OwnerIdentity) -> OwnerMatch {
    if owner.uid.is_some_and(|uid| uid != caller.uid) {
        return OwnerMatch::DifferentUser;
    }
    let caller_disp = caller.display.as_deref().and_then(normalize_x11_display);
    let owner_disp = owner.display.as_deref().and_then(normalize_x11_display);
    let caller_wl = caller
        .wayland_display
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let owner_wl = owner
        .wayland_display
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if caller.is_x11 {
        if let (Some(c), Some(o)) = (&caller_disp, &owner_disp) {
            if c != o {
                return OwnerMatch::OtherSession;
            }
        }
    } else if let (Some(c), Some(o)) = (caller_wl, owner_wl) {
        if c != o {
            return OwnerMatch::OtherSession;
        }
    }

    if let (Some(c_sess), Some(o_sess)) = (&caller.logind_session, &owner.logind_session) {
        if c_sess == o_sess {
            return OwnerMatch::Match;
        }
        if caller.is_x11 && caller_disp.is_some() && owner_disp == caller_disp {
            return OwnerMatch::Match;
        }
        if !caller.is_x11 && caller_wl.is_some() && owner_wl == caller_wl {
            return OwnerMatch::Match;
        }
        return OwnerMatch::OtherSession;
    }

    // One or both sides run outside a logind session scope (e.g.
    // `user@<uid>.service` or a systemd-less container) on the same UID's
    // session bus. Reject a pure-Wayland compositor when the caller targets an
    // X11-only display (such as `Xvfb` on a Wayland host).
    if caller.is_x11
        && owner_disp.is_none()
        && (owner_wl.is_some()
            || owner
                .session_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("wayland")))
    {
        return OwnerMatch::OtherSession;
    }

    OwnerMatch::Match
}

/// Summary of one `org.freedesktop.login1.Session` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LogindSession {
    pub id: String,
    pub path: String,
    pub uid: u32,
    pub display: Option<String>,
    pub session_type: String,
    pub state: String,
    pub locked_hint: Option<bool>,
}

fn is_graphical_session_type(kind: &str) -> bool {
    kind.eq_ignore_ascii_case("x11") || kind.eq_ignore_ascii_case("wayland")
}

/// Resolve `LockedHint` for the caller's target graphical session from a list
/// of `logind` sessions. Returns `None` when no matching graphical session
/// applies (for example, a headless `Xvfb :99` session with no logind entry).
pub(crate) fn select_logind_locked(
    caller: &CallerIdentity,
    sessions: &[LogindSession],
) -> Option<bool> {
    let caller_disp = caller.display.as_deref().and_then(normalize_x11_display);
    let active: Vec<&LogindSession> = sessions
        .iter()
        .filter(|s| s.uid == caller.uid && !s.state.eq_ignore_ascii_case("closing"))
        .collect();

    if let Some(caller_path) = caller.logind_session.as_deref() {
        if let Some(session) = active.iter().copied().find(|s| s.path == caller_path) {
            let sess_disp = session.display.as_deref().and_then(normalize_x11_display);
            if is_graphical_session_type(&session.session_type) || sess_disp.is_some() {
                if caller.is_x11 && caller_disp.is_some() && sess_disp.is_some() {
                    if caller_disp == sess_disp {
                        return session.locked_hint;
                    }
                    // Caller targets a different X11 display (e.g. `xvfb-run`
                    // launched inside a desktop terminal); keep looking for a
                    // session matching `caller_disp` instead.
                } else {
                    return session.locked_hint;
                }
            }
        }
    }

    if let Some(target_disp) = caller_disp.as_deref() {
        let mut saw_unlocked = false;
        for session in &active {
            if !is_graphical_session_type(&session.session_type) {
                continue;
            }
            let sess_disp = session.display.as_deref().and_then(normalize_x11_display);
            if sess_disp.as_deref() != Some(target_disp) {
                continue;
            }
            match session.locked_hint {
                Some(true) => return Some(true),
                Some(false) => saw_unlocked = true,
                None => {}
            }
        }
        if saw_unlocked {
            return Some(false);
        }
        if caller.is_x11 {
            return None;
        }
    }

    if !caller.is_x11 {
        if let Some(session_id) = caller
            .xdg_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(session) = active.iter().copied().find(|s| s.id == session_id) {
                if is_graphical_session_type(&session.session_type) {
                    return session.locked_hint;
                }
            }
        }
    }

    None
}

/// Outcome of probing a single owned screensaver well-known name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServiceProbe {
    /// `GetActive()` returned `true` or `false`.
    Active(bool),
    /// The name disappeared or does not implement `GetActive` at this endpoint.
    Unsupported,
    /// The owner belongs to a different user or graphical session.
    OtherSession,
    /// An owned, matching screensaver failed to answer.
    Failed(String),
}

/// Whether the session D-Bus was reached for probing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionBusStatus {
    Connected,
    /// No session bus address existed or connecting failed immediately.
    Absent(String),
    /// The session bus connected, but enumerating owned names failed.
    Failed(String),
}

/// Classify a D-Bus daemon error while resolving a screensaver service's owner
/// (`GetNameOwner`, `GetConnectionUnixUser`, `GetConnectionUnixProcessID`).
/// Only missing-name errors mean the owner disappeared concurrently and become
/// [`ServiceProbe::Unsupported`]; `NotSupported`, `Unknown*`, and all other
/// daemon errors fail closed as [`ServiceProbe::Failed`] so an owned
/// screensaver cannot be skipped when a bus daemon or proxy cannot report its
/// owner.
pub(crate) fn classify_owner_lookup_error(
    error_name: Option<&str>,
    detail: String,
) -> ServiceProbe {
    match error_name {
        Some(
            "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.ServiceUnknown",
        ) => ServiceProbe::Unsupported,
        _ => ServiceProbe::Failed(detail),
    }
}

/// Classify a D-Bus method error from calling `GetActive` on a screensaver
/// service. Missing-name, missing-method/object/interface, and `NotSupported`
/// errors are treated as [`ServiceProbe::Unsupported`] (for example, when a
/// service exited concurrently or only implements the freedesktop idle-inhibit
/// `Inhibit`/`UnInhibit` methods, as GNOME's `org.freedesktop.ScreenSaver`
/// endpoint does); all other errors become [`ServiceProbe::Failed`].
pub(crate) fn classify_service_error(error_name: Option<&str>, detail: String) -> ServiceProbe {
    match error_name {
        Some(
            "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.NotSupported",
        ) => ServiceProbe::Unsupported,
        _ => ServiceProbe::Failed(detail),
    }
}

/// Combine all matching screensaver probe results with `logind`'s `LockedHint`
/// fallback and the session-bus status into one [`LockState`].
pub(crate) fn classify_lock(
    service_probes: &[(&str, ServiceProbe)],
    logind_locked: Option<bool>,
    session_bus_status: &SessionBusStatus,
) -> LockState {
    for (service, probe) in service_probes {
        if let ServiceProbe::Active(true) = probe {
            return LockState::Locked(format!(
                "the session screensaver ({service}) reports itself active"
            ));
        }
    }
    if logind_locked == Some(true) {
        return LockState::Locked("logind reports the session locked (LockedHint=true)".into());
    }
    for (service, probe) in service_probes {
        if let ServiceProbe::Failed(reason) = probe {
            return LockState::Unknown(format!("{service}.GetActive: {reason}"));
        }
    }
    if service_probes
        .iter()
        .any(|(_, probe)| matches!(probe, ServiceProbe::Active(false)))
        || logind_locked == Some(false)
    {
        return LockState::Unlocked;
    }
    match session_bus_status {
        SessionBusStatus::Failed(reason) => LockState::Unknown(reason.clone()),
        SessionBusStatus::Connected => {
            LockState::Unavailable("no matching session screensaver service is owned".into())
        }
        SessionBusStatus::Absent(reason) => LockState::Unavailable(reason.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::screen_lock::{
        admit, capture_if_unlocked, is_screen_locked_error, LockScope, ScreenLocked,
    };

    fn x11_caller(display: Option<&str>, session: Option<&str>) -> CallerIdentity {
        CallerIdentity {
            uid: 1000,
            logind_session: session.map(str::to_owned),
            display: display.map(str::to_owned),
            wayland_display: None,
            xdg_session_id: None,
            is_x11: true,
        }
    }

    fn owner(
        uid: u32,
        session: Option<&str>,
        display: Option<&str>,
        wayland_display: Option<&str>,
        session_type: Option<&str>,
    ) -> OwnerIdentity {
        OwnerIdentity {
            uid: Some(uid),
            logind_session: session.map(str::to_owned),
            display: display.map(str::to_owned),
            wayland_display: wayland_display.map(str::to_owned),
            session_type: session_type.map(str::to_owned),
        }
    }

    #[test]
    fn candidate_services_prioritize_desktop_and_always_include_all_five() {
        let unset = candidate_services(&[None, None, None]);
        assert_eq!(unset, ALL_SERVICES);

        let ubuntu_gnome = candidate_services(&[Some("ubuntu:GNOME"), None, None]);
        assert_eq!(ubuntu_gnome[0], GNOME);
        assert_eq!(ubuntu_gnome.len(), 5);

        let lower_session = candidate_services(&[None, Some("gnome-xorg"), None]);
        assert_eq!(lower_session[0], GNOME);

        let kde = candidate_services(&[Some("KDE"), None, None]);
        assert_eq!(kde[0], FREEDESKTOP);
        assert!(kde.contains(&GNOME));
        assert_eq!(kde.len(), 5);

        let xfce = candidate_services(&[Some("XFCE"), None, None]);
        assert_eq!(xfce[0], XFCE);
        assert_eq!(xfce.len(), 5);

        let mate = candidate_services(&[None, None, Some("mate")]);
        assert_eq!(mate[0], MATE);

        let cinnamon = candidate_services(&[Some("X-Cinnamon"), None, None]);
        assert_eq!(cinnamon[0], CINNAMON);
    }

    #[test]
    fn normalize_x11_display_strips_numeric_screen_suffix_only() {
        assert_eq!(normalize_x11_display(":0").as_deref(), Some(":0"));
        assert_eq!(normalize_x11_display(":0.0").as_deref(), Some(":0"));
        assert_eq!(normalize_x11_display(" :99.1 ").as_deref(), Some(":99"));
        assert_eq!(
            normalize_x11_display("localhost:10.0").as_deref(),
            Some("localhost:10")
        );
        assert_eq!(normalize_x11_display("unix:0.0").as_deref(), Some("unix:0"));
        assert_eq!(normalize_x11_display(""), None);
        assert_eq!(normalize_x11_display("   "), None);
        assert_eq!(
            normalize_x11_display("/tmp/com.apple.launchd:org.xquartz").as_deref(),
            Some("/tmp/com.apple.launchd:org.xquartz")
        );
    }

    #[test]
    fn env_var_from_environ_matches_exact_key_only() {
        let blob = b"OLD_DISPLAY=:5\0DISPLAY=:0\0EMPTY=\0WAYLAND_DISPLAY=wayland-0\0";
        assert_eq!(
            env_var_from_environ(blob, b"DISPLAY").as_deref(),
            Some(":0")
        );
        assert_eq!(env_var_from_environ(blob, b"EMPTY"), None);
        assert_eq!(
            env_var_from_environ(blob, b"WAYLAND_DISPLAY").as_deref(),
            Some("wayland-0")
        );
        assert_eq!(env_var_from_environ(blob, b"MISSING"), None);
    }

    #[test]
    fn owner_matching_handles_systemd_user_service_ssh_and_xvfb_isolation() {
        // Same session and same display.
        assert_eq!(
            owner_matches_caller(
                &x11_caller(Some(":0.0"), Some("/s2")),
                &owner(1000, Some("/s2"), Some(":0"), None, Some("x11")),
            ),
            OwnerMatch::Match
        );
        // Different UID is never trusted.
        assert_eq!(
            owner_matches_caller(
                &x11_caller(Some(":0"), Some("/s2")),
                &owner(1001, Some("/s2"), Some(":0"), None, Some("x11")),
            ),
            OwnerMatch::DifferentUser
        );
        // gnome-shell under `user@1000.service` (no logind session for owner).
        assert_eq!(
            owner_matches_caller(
                &x11_caller(Some(":0"), Some("/s2")),
                &owner(1000, None, Some(":0"), None, Some("x11")),
            ),
            OwnerMatch::Match
        );
        // Both caller and owner under `user@1000.service` (or container without logind).
        assert_eq!(
            owner_matches_caller(
                &x11_caller(Some(":0"), None),
                &owner(1000, None, Some(":0"), None, None),
            ),
            OwnerMatch::Match
        );
        // SSH caller targeting GNOME X11's `:0` across distinct logind sessions.
        assert_eq!(
            owner_matches_caller(
                &x11_caller(Some(":0"), Some("/s5")),
                &owner(1000, Some("/s2"), Some(":0"), None, Some("x11")),
            ),
            OwnerMatch::Match
        );
        // Distinct logind sessions with no owner display do not match.
        assert_eq!(
            owner_matches_caller(
                &x11_caller(Some(":0"), Some("/s5")),
                &owner(1000, Some("/s2"), None, None, Some("x11")),
            ),
            OwnerMatch::OtherSession
        );
        // Xvfb `:99` launched inside or beside a locked `:0` GNOME session is isolated.
        assert_eq!(
            owner_matches_caller(
                &x11_caller(Some(":99"), Some("/s2")),
                &owner(1000, Some("/s2"), Some(":0"), None, Some("x11")),
            ),
            OwnerMatch::OtherSession
        );
        assert_eq!(
            owner_matches_caller(
                &x11_caller(Some(":99"), None),
                &owner(1000, None, Some(":0"), None, Some("x11")),
            ),
            OwnerMatch::OtherSession
        );
        // Xvfb `:99` does not match a pure-Wayland compositor whose DISPLAY is unset.
        assert_eq!(
            owner_matches_caller(
                &x11_caller(Some(":99"), None),
                &owner(1000, None, None, Some("wayland-0"), Some("wayland")),
            ),
            OwnerMatch::OtherSession
        );
        assert_eq!(
            owner_matches_caller(
                &x11_caller(Some(":99"), None),
                &owner(1000, None, None, None, Some("wayland")),
            ),
            OwnerMatch::OtherSession
        );
        // GNOME Wayland compositor itself starts before WAYLAND_DISPLAY is exported.
        let wl_caller = CallerIdentity {
            uid: 1000,
            logind_session: None,
            display: Some(":0".into()),
            wayland_display: Some("wayland-0".into()),
            xdg_session_id: Some("2".into()),
            is_x11: false,
        };
        assert_eq!(
            owner_matches_caller(&wl_caller, &owner(1000, None, None, None, Some("wayland")),),
            OwnerMatch::Match
        );
        // Different WAYLAND_DISPLAY (nested compositor vs host) is isolated.
        assert_eq!(
            owner_matches_caller(
                &wl_caller,
                &owner(1000, None, None, Some("wayland-1"), Some("wayland")),
            ),
            OwnerMatch::OtherSession
        );
    }

    #[test]
    fn definite_x11_display_decision_matches_owner_rules() {
        let x11 = x11_caller(Some(":0"), None);
        assert!(x11.has_definite_x11_display_decision(Some(":0.0")));
        assert!(x11.has_definite_x11_display_decision(Some(":99")));
        assert!(!x11.has_definite_x11_display_decision(None));
        assert!(!x11.has_definite_x11_display_decision(Some("")));

        let no_disp = x11_caller(None, None);
        assert!(!no_disp.has_definite_x11_display_decision(Some(":0")));

        let wl = CallerIdentity {
            uid: 1000,
            logind_session: None,
            display: Some(":0".into()),
            wayland_display: Some("wayland-0".into()),
            xdg_session_id: None,
            is_x11: false,
        };
        assert!(!wl.has_definite_x11_display_decision(Some(":0")));
    }

    #[test]
    fn select_logind_locked_matches_display_and_isolates_xvfb() {
        let sessions = vec![
            LogindSession {
                id: "2".into(),
                path: "/s2".into(),
                uid: 1000,
                display: Some(":0".into()),
                session_type: "x11".into(),
                state: "active".into(),
                locked_hint: Some(true),
            },
            LogindSession {
                id: "5".into(),
                path: "/s5".into(),
                uid: 1000,
                display: None,
                session_type: "tty".into(),
                state: "active".into(),
                locked_hint: Some(false),
            },
            LogindSession {
                id: "9".into(),
                path: "/s9".into(),
                uid: 1000,
                display: Some(":1".into()),
                session_type: "x11".into(),
                state: "closing".into(),
                locked_hint: Some(true),
            },
            LogindSession {
                id: "10".into(),
                path: "/s10".into(),
                uid: 1001,
                display: Some(":2".into()),
                session_type: "x11".into(),
                state: "active".into(),
                locked_hint: Some(true),
            },
            LogindSession {
                id: "11".into(),
                path: "/s11".into(),
                uid: 1000,
                display: None,
                session_type: "wayland".into(),
                state: "active".into(),
                locked_hint: Some(true),
            },
        ];

        // Direct match in session 2.
        assert_eq!(
            select_logind_locked(&x11_caller(Some(":0"), Some("/s2")), &sessions),
            Some(true)
        );
        // SSH caller targeting `:0.0` finds session 2.
        assert_eq!(
            select_logind_locked(&x11_caller(Some(":0.0"), Some("/s5")), &sessions),
            Some(true)
        );
        // Xvfb `:99` inside session 2 does NOT inherit session 2's lock.
        assert_eq!(
            select_logind_locked(&x11_caller(Some(":99"), Some("/s2")), &sessions),
            None
        );
        // Closing session and other-UID session are ignored.
        assert_eq!(
            select_logind_locked(&x11_caller(Some(":1"), None), &sessions),
            None
        );
        assert_eq!(
            select_logind_locked(&x11_caller(Some(":2"), None), &sessions),
            None
        );
        // Wayland caller matches via XDG_SESSION_ID when outside the session scope.
        let wl = CallerIdentity {
            uid: 1000,
            logind_session: None,
            display: None,
            wayland_display: Some("wayland-0".into()),
            xdg_session_id: Some("11".into()),
            is_x11: false,
        };
        assert_eq!(select_logind_locked(&wl, &sessions), Some(true));
    }

    #[test]
    fn classify_service_error_distinguishes_unsupported_from_failures() {
        for name in [
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.NotSupported",
        ] {
            assert_eq!(
                classify_service_error(Some(name), "err".into()),
                ServiceProbe::Unsupported,
                "{name}"
            );
        }
        assert_eq!(
            classify_service_error(
                Some("org.freedesktop.DBus.Error.NotSupported"),
                "This method is not part of the idle inhibition specification: \
                 https://specifications.freedesktop.org/idle-inhibit-spec/latest/"
                    .into(),
            ),
            ServiceProbe::Unsupported
        );
        for name in [
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.Timeout",
            "org.freedesktop.DBus.Error.TimedOut",
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.AuthFailed",
            "org.freedesktop.DBus.Error.Disconnected",
            "org.freedesktop.DBus.Error.IOError",
            "org.freedesktop.DBus.Error.NoServer",
            "org.freedesktop.DBus.Error.Failed",
            "org.freedesktop.DBus.Error.InvalidArgs",
        ] {
            assert_eq!(
                classify_service_error(Some(name), "err".into()),
                ServiceProbe::Failed("err".into()),
                "{name}"
            );
        }
        assert_eq!(
            classify_service_error(None, "io".into()),
            ServiceProbe::Failed("io".into())
        );
    }

    #[test]
    fn classify_owner_lookup_error_only_ignores_vanished_names() {
        for name in [
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.ServiceUnknown",
        ] {
            assert_eq!(
                classify_owner_lookup_error(Some(name), "gone".into()),
                ServiceProbe::Unsupported,
                "{name}"
            );
        }
        for name in [
            "org.freedesktop.DBus.Error.NotSupported",
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.UnixProcessIdUnknown",
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.NoReply",
        ] {
            assert_eq!(
                classify_owner_lookup_error(Some(name), "err".into()),
                ServiceProbe::Failed("err".into()),
                "{name}"
            );
        }
        assert_eq!(
            classify_owner_lookup_error(None, "io".into()),
            ServiceProbe::Failed("io".into())
        );
    }

    #[test]
    fn classify_lock_precedence_and_headless_safety() {
        let connected = SessionBusStatus::Connected;
        let absent = SessionBusStatus::Absent("no bus".into());
        let failed = SessionBusStatus::Failed("ListNames failed".into());

        // Active(true) beats Active(false) and Failed.
        assert!(matches!(
            classify_lock(
                &[
                    ("org.freedesktop.ScreenSaver", ServiceProbe::Active(false)),
                    ("org.gnome.ScreenSaver", ServiceProbe::Active(true)),
                ],
                Some(false),
                &connected
            ),
            LockState::Locked(_)
        ));
        // logind LockedHint=true locks even when session bus is absent or a stub returned false.
        assert!(matches!(
            classify_lock(&[], Some(true), &absent),
            LockState::Locked(_)
        ));
        assert!(matches!(
            classify_lock(
                &[("org.freedesktop.ScreenSaver", ServiceProbe::Active(false))],
                Some(true),
                &connected
            ),
            LockState::Locked(_)
        ));
        // Failure on an owned matching service becomes Unknown (not Unavailable or Unlocked).
        assert!(matches!(
            classify_lock(
                &[(
                    "org.gnome.ScreenSaver",
                    ServiceProbe::Failed("timeout".into())
                )],
                Some(false),
                &connected
            ),
            LockState::Unknown(_)
        ));
        // Unsupported/other-session names on a connected bus yield Unavailable (headless-safe).
        assert!(matches!(
            classify_lock(
                &[
                    ("org.freedesktop.ScreenSaver", ServiceProbe::Unsupported),
                    ("org.gnome.ScreenSaver", ServiceProbe::OtherSession),
                ],
                None,
                &connected
            ),
            LockState::Unavailable(_)
        ));
        // Absent bus and no logind session yield Unavailable (headless Xvfb / CI).
        assert!(matches!(
            classify_lock(&[], None, &absent),
            LockState::Unavailable(_)
        ));
        // Connected bus that failed ListNames yields Unknown.
        assert!(matches!(
            classify_lock(&[], None, &failed),
            LockState::Unknown(_)
        ));
        // Clean Active(false) or logind LockedHint=false yields Unlocked.
        assert_eq!(
            classify_lock(
                &[("org.gnome.ScreenSaver", ServiceProbe::Active(false))],
                None,
                &connected
            ),
            LockState::Unlocked
        );
        assert_eq!(
            classify_lock(&[], Some(false), &absent),
            LockState::Unlocked
        );
    }

    #[test]
    fn classify_lock_falls_through_freedesktop_not_supported_and_preserves_fail_closed() {
        let connected = SessionBusStatus::Connected;
        let not_supported = || {
            classify_service_error(
                Some("org.freedesktop.DBus.Error.NotSupported"),
                "This method is not part of the idle inhibition specification: \
                 https://specifications.freedesktop.org/idle-inhibit-spec/latest/"
                    .into(),
            )
        };

        // Ubuntu GNOME exposes org.freedesktop.ScreenSaver for idle-inhibit only
        // (GetActive -> NotSupported) alongside org.gnome.ScreenSaver.
        let ubuntu_gnome =
            candidate_services(&[Some("ubuntu:GNOME"), Some("ubuntu"), Some("ubuntu")]);
        assert_eq!(ubuntu_gnome[0], GNOME);
        assert!(ubuntu_gnome.contains(&FREEDESKTOP));

        // Unlocked regardless of probe order (GNOME-first or freedesktop-first).
        assert_eq!(
            classify_lock(
                &[
                    (FREEDESKTOP.service, not_supported()),
                    (GNOME.service, ServiceProbe::Active(false)),
                ],
                None,
                &connected
            ),
            LockState::Unlocked
        );
        assert_eq!(
            classify_lock(
                &[
                    (GNOME.service, ServiceProbe::Active(false)),
                    (FREEDESKTOP.service, not_supported()),
                ],
                Some(false),
                &connected
            ),
            LockState::Unlocked
        );

        // Sibling desktop screensavers also resolve when freedesktop is NotSupported.
        for sibling in [CINNAMON, MATE, XFCE] {
            assert_eq!(
                classify_lock(
                    &[
                        (FREEDESKTOP.service, not_supported()),
                        (sibling.service, ServiceProbe::Active(false)),
                    ],
                    None,
                    &connected
                ),
                LockState::Unlocked,
                "{}",
                sibling.service
            );
            assert!(
                matches!(
                    classify_lock(
                        &[
                            (FREEDESKTOP.service, not_supported()),
                            (sibling.service, ServiceProbe::Active(true)),
                        ],
                        Some(false),
                        &connected
                    ),
                    LockState::Locked(_)
                ),
                "{}",
                sibling.service
            );
        }

        // NotSupported on freedesktop + Locked on GNOME stays Locked.
        assert!(matches!(
            classify_lock(
                &[
                    (FREEDESKTOP.service, not_supported()),
                    (GNOME.service, ServiceProbe::Active(true)),
                ],
                Some(false),
                &connected
            ),
            LockState::Locked(_)
        ));
        // Locked on freedesktop is never overridden by an unlocked fallback.
        assert!(matches!(
            classify_lock(
                &[
                    (FREEDESKTOP.service, ServiceProbe::Active(true)),
                    (GNOME.service, ServiceProbe::Active(false)),
                ],
                Some(false),
                &connected
            ),
            LockState::Locked(_)
        ));
        // logind LockedHint=true still locks when freedesktop is NotSupported and GNOME is absent.
        assert!(matches!(
            classify_lock(
                &[
                    (FREEDESKTOP.service, not_supported()),
                    (
                        GNOME.service,
                        classify_service_error(
                            Some("org.freedesktop.DBus.Error.ServiceUnknown"),
                            "not owned".into(),
                        ),
                    ),
                ],
                Some(true),
                &connected
            ),
            LockState::Locked(_)
        ));

        // NotSupported + absent/vanished GNOME without logind matches the existing
        // Unavailable contract (never Unlocked; WindowInput without focus refuses).
        for missing_err in [
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
        ] {
            let state = classify_lock(
                &[
                    (FREEDESKTOP.service, not_supported()),
                    (
                        GNOME.service,
                        classify_service_error(Some(missing_err), "missing".into()),
                    ),
                ],
                None,
                &connected,
            );
            assert!(matches!(state, LockState::Unavailable(_)), "{missing_err}");
            assert!(admit(LockScope::WindowInput, &state, None).is_err());
            assert!(admit(LockScope::WindowInput, &state, Some(false)).is_err());
        }

        // UnknownMethod / UnknownInterface / UnknownObject fall through cleanly to GNOME.
        for unsupported_err in [
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.UnknownObject",
        ] {
            let probe = classify_service_error(Some(unsupported_err), "unsupported".into());
            assert_eq!(
                classify_lock(
                    &[
                        (FREEDESKTOP.service, probe.clone()),
                        (GNOME.service, ServiceProbe::Active(false)),
                    ],
                    None,
                    &connected
                ),
                LockState::Unlocked,
                "{unsupported_err}"
            );
            assert!(
                matches!(
                    classify_lock(
                        &[
                            (FREEDESKTOP.service, probe),
                            (GNOME.service, ServiceProbe::Active(true)),
                        ],
                        None,
                        &connected
                    ),
                    LockState::Locked(_)
                ),
                "{unsupported_err}"
            );
        }

        // Transport, timeout, and access-denied errors fail closed as Unknown even
        // when another candidate or logind reports unlocked, and refuse all input scopes.
        for hard_err in [
            Some("org.freedesktop.DBus.Error.NoReply"),
            Some("org.freedesktop.DBus.Error.AccessDenied"),
            Some("org.freedesktop.DBus.Error.AuthFailed"),
            None,
        ] {
            let state = classify_lock(
                &[
                    (GNOME.service, ServiceProbe::Active(false)),
                    (
                        FREEDESKTOP.service,
                        classify_service_error(hard_err, "probe failed".into()),
                    ),
                ],
                Some(false),
                &connected,
            );
            assert!(matches!(state, LockState::Unknown(_)), "{hard_err:?}");
            for scope in [
                LockScope::WindowInput,
                LockScope::TargetBoundInput,
                LockScope::DesktopInput,
            ] {
                assert!(
                    admit(scope, &state, Some(true)).is_err(),
                    "{hard_err:?} {scope:?}"
                );
            }
            let gnome_failed = classify_lock(
                &[
                    (FREEDESKTOP.service, not_supported()),
                    (
                        GNOME.service,
                        classify_service_error(hard_err, "probe failed".into()),
                    ),
                ],
                None,
                &connected,
            );
            assert!(
                matches!(gnome_failed, LockState::Unknown(_)),
                "{hard_err:?}"
            );
        }
    }

    #[test]
    fn capture_if_unlocked_blocks_only_provably_locked_states() {
        use std::cell::Cell;

        let calls = Cell::new(0usize);
        let locked_err = capture_if_unlocked(
            || {
                LockState::Locked(
                    "the session screensaver (org.gnome.ScreenSaver) reports itself active".into(),
                )
            },
            || {
                calls.set(calls.get() + 1);
                Ok("stale-frame")
            },
        )
        .unwrap_err();
        assert_eq!(calls.get(), 0, "locked session must never invoke capture");
        assert!(is_screen_locked_error(&locked_err), "{locked_err:#}");
        assert!(locked_err.is::<ScreenLocked>());
        assert!(
            locked_err.to_string().starts_with("screen_locked:")
                && locked_err.to_string().contains("org.gnome.ScreenSaver")
                && locked_err
                    .to_string()
                    .contains("no screenshot was captured"),
            "{locked_err}"
        );
        // Wrapped errors keep `is_screen_locked_error` true via the cause chain.
        let wrapped = locked_err.context("capture failed");
        assert!(is_screen_locked_error(&wrapped));

        // logind LockedHint=true also refuses capture without calling the backend.
        let logind_state =
            classify_lock(&[], Some(true), &SessionBusStatus::Absent("no bus".into()));
        let logind_err = capture_if_unlocked(
            || logind_state,
            || {
                calls.set(calls.get() + 1);
                Ok("stale-frame")
            },
        )
        .unwrap_err();
        assert_eq!(calls.get(), 0);
        assert!(is_screen_locked_error(&logind_err));

        // Unlocked, absent D-Bus, headless Xvfb isolated from a locked :0
        // desktop, and transient probe failures all admit capture.
        let xvfb_state = classify_lock(
            &[("org.gnome.ScreenSaver", ServiceProbe::OtherSession)],
            select_logind_locked(
                &x11_caller(Some(":99"), Some("/s2")),
                &[LogindSession {
                    id: "2".into(),
                    path: "/s2".into(),
                    uid: 1000,
                    display: Some(":0".into()),
                    session_type: "x11".into(),
                    state: "active".into(),
                    locked_hint: Some(true),
                }],
            ),
            &SessionBusStatus::Connected,
        );
        let absent_dbus = classify_lock(&[], None, &SessionBusStatus::Absent("no bus".into()));
        let bare_bus = classify_lock(&[], None, &SessionBusStatus::Connected);
        let unlocked = classify_lock(
            &[("org.gnome.ScreenSaver", ServiceProbe::Active(false))],
            Some(false),
            &SessionBusStatus::Connected,
        );
        let transient_unknown = classify_lock(
            &[(
                "org.gnome.ScreenSaver",
                ServiceProbe::Failed("timeout".into()),
            )],
            None,
            &SessionBusStatus::Connected,
        );
        for (expected_calls, state) in [
            (1, unlocked),
            (2, absent_dbus),
            (3, bare_bus),
            (4, xvfb_state),
            (5, transient_unknown),
        ] {
            let frame = capture_if_unlocked(
                || state,
                || {
                    calls.set(calls.get() + 1);
                    Ok("fresh-frame")
                },
            )
            .expect("unlocked/headless/unknown capture must proceed");
            assert_eq!(frame, "fresh-frame");
            assert_eq!(calls.get(), expected_calls);
        }

        // Non-lock backend errors propagate untouched without being tagged locked.
        let io_err = capture_if_unlocked(
            || LockState::Unlocked,
            || Err::<(), _>(anyhow::anyhow!("BadDrawable")),
        )
        .unwrap_err();
        assert!(!is_screen_locked_error(&io_err));
        assert!(!is_screen_locked_error(&anyhow::anyhow!(
            "screen_locked_other: nope"
        )));
        assert!(is_screen_locked_error(&anyhow::anyhow!(
            "screen_locked: active"
        )));
    }
}
