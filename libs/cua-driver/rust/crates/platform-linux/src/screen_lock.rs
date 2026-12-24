// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure screen-lock probe ordering, session matching, admission decisions, and
//! refusal guards for Linux input and capture tools.
//!
//! Kept free of D-Bus, X11, and `/proc` I/O so the classification, session
//! matching, admission rules, and guard wrapper are unit-tested on every host,
//! not only on Linux.

use std::future::Future;

use async_trait::async_trait;
use cua_driver_core::{
    background_input::refusal_codes,
    protocol::ToolResult,
    tool::{ProtectedResourceOwnership, ProtectedResourceScopeError, Tool, ToolDef},
};
use serde_json::{json, Value};

const SCREEN_LOCKED_CODE: &str = refusal_codes::SCREEN_LOCKED;
const LOCK_UNKNOWN_PREFIX: &str = "foreground_unavailable: the lock state is unknown";
const CAPTURE_SCREEN_LOCKED_SUGGESTION: &str = "Unlock the session and retry to capture a fresh \
    screenshot, or read the accessibility tree with include_screenshot:false.";

/// Typed error returned when an operation is refused because the Linux session
/// screen is locked or its screensaver is active.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{SCREEN_LOCKED_CODE}: {message}")]
pub(crate) struct ScreenLocked {
    pub message: String,
}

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

/// Result of probing the session's screen-lock state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockState {
    /// A matching screensaver or `logind` session reports the screen locked.
    Locked(String),
    /// A matching lock source reported unlocked and none reported locked or
    /// failed.
    Unlocked,
    /// No lock source applies to this session (e.g. headless `Xvfb`, a
    /// container without a screensaver or `logind`, or a compositor that
    /// exposes no lock state).
    Unavailable(String),
    /// A matching lock source is present (or a live bus/probe failed or timed
    /// out), so the session could not be confirmed unlocked.
    Unknown(String),
}

/// What an operation addresses when evaluated against [`LockState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockScope {
    WindowInput,
    /// Window input whose route addresses or activates the target itself,
    /// without the shared foreground transaction's focus read-back (including
    /// background AT-SPI, MPX, XSendEvent, and `LeaveFocused` foreground runs).
    TargetBoundInput,
    DesktopInput,
    Capture,
}

impl LockScope {
    /// Only the host can opt into direct desktop input. A delivery mode
    /// supplied by a tool cannot relax this rule or authorize a capture.
    pub(crate) fn needs_probe(self) -> bool {
        self == Self::Capture || !cua_driver_core::desktop_state::DesktopMode::foreground()
    }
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

/// Decide whether `locked` admits an operation of `scope`.
///
/// - [`LockState::Locked`] refuses every scope with `screen_locked:`.
/// - [`LockState::Unlocked`] admits every scope.
/// - [`LockState::Unknown`] (a live lock source is present or the probe failed
///   or timed out) refuses every input scope — even when `focused == Some(true)`
///   — because X11 focus read-back cannot rule out a lock-screen grab.
/// - [`LockState::Unavailable`] (no lock source applies, such as headless
///   `Xvfb` or compositors without lock reporting) admits `TargetBoundInput`,
///   `DesktopInput`, and `Capture`, and admits `WindowInput` only when the
///   target's exact focus was read back as `Some(true)`.
pub(crate) fn admit(
    scope: LockScope,
    locked: &LockState,
    focused: Option<bool>,
) -> anyhow::Result<()> {
    match (locked, scope) {
        (LockState::Locked(why), LockScope::Capture) => Err(ScreenLocked {
            message: format!(
                "{why}; windows may not be painted while the screen is locked, \
                 so no screenshot was captured"
            ),
        }
        .into()),
        (LockState::Locked(why), _) => Err(ScreenLocked {
            message: format!("{why}, so nothing was sent or captured"),
        }
        .into()),
        (LockState::Unlocked, _) | (LockState::Unknown(_), LockScope::Capture) => Ok(()),
        (LockState::Unknown(why), _) => {
            anyhow::bail!("{LOCK_UNKNOWN_PREFIX} ({why}); nothing was sent")
        }
        (
            LockState::Unavailable(_),
            LockScope::TargetBoundInput | LockScope::DesktopInput | LockScope::Capture,
        ) => Ok(()),
        (LockState::Unavailable(_), LockScope::WindowInput) if focused == Some(true) => Ok(()),
        (LockState::Unavailable(why), LockScope::WindowInput) => {
            anyhow::bail!("{LOCK_UNKNOWN_PREFIX} ({why}) and the target's focus was not read back")
        }
    }
}

/// Pick the entry-guard [`LockScope`] for a tool call's arguments.
pub(crate) fn scope_for_args(args: &Value) -> LockScope {
    let desktop = args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.pointer("/target/kind").and_then(Value::as_str) == Some("desktop")
        || (args.get("coordinate_frame").and_then(Value::as_str) == Some("desktop")
            && args.get("pid").is_none());
    if desktop {
        LockScope::DesktopInput
    } else {
        LockScope::TargetBoundInput
    }
}

fn screen_locked_result(message: String) -> ToolResult {
    let hint = "The Linux session screen is locked, so nothing was sent. Unlock the session and \
                retry; do not retry with foreground delivery while locked.";
    let structured = json!({
        "code": SCREEN_LOCKED_CODE,
        "effect": "refused",
        "reason": message,
        "detail": message,
        "hint": hint,
    });
    ToolResult::error(message).with_structured(structured)
}

fn lock_unknown_result(message: String) -> ToolResult {
    let hint = "The Linux session's lock state could not be confirmed unlocked, so nothing was \
                sent. Confirm the session is unlocked and retry.";
    let structured = json!({
        "code": "foreground_unavailable",
        "effect": "none",
        "reason": message,
        "detail": message,
        "hint": hint,
    });
    ToolResult::error(message).with_structured(structured)
}

fn is_screen_locked_message(text: &str) -> bool {
    text.strip_prefix(SCREEN_LOCKED_CODE)
        .is_some_and(|rest| rest.starts_with(':'))
}

/// Whether `error` carries a [`ScreenLocked`] refusal (either anywhere in its
/// cause chain or via the stable `screen_locked:` prefix).
pub(crate) fn is_screen_locked_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<ScreenLocked>())
        || is_screen_locked_message(&error.to_string())
}

/// Run `capture` only when `probe` does not report the session screen locked.
///
/// Admits [`LockState::Unlocked`], [`LockState::Unavailable`] (headless
/// `Xvfb`, containers without D-Bus or `logind`, or compositors that expose no
/// lock state), and [`LockState::Unknown`] (transient probe failures), so
/// screenshots are refused only when the session is provably locked or its
/// screensaver is active.
pub(crate) fn capture_if_unlocked<T>(
    probe: impl FnOnce() -> LockState,
    capture: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    admit(LockScope::Capture, &probe(), None)?;
    capture()
}

/// Run `primary`, falling back to `fallback` only when `primary` fails for a
/// reason other than a locked screen.
pub(crate) fn capture_with_lock_preserving_fallback<T>(
    primary: impl FnOnce() -> anyhow::Result<T>,
    fallback: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match primary() {
        Ok(value) => Ok(value),
        Err(error) if is_screen_locked_error(&error) => Err(error),
        Err(_) => fallback(),
    }
}

/// Structured `screenshot_error` payload for `get_window_state` when a window
/// screenshot is withheld because the Linux session screen is locked.
pub(crate) fn window_screenshot_error_payload(window_id: u64, error: &anyhow::Error) -> Value {
    json!({
        "code": SCREEN_LOCKED_CODE,
        "window_id": window_id,
        "reason": error.to_string(),
        "suggestion": CAPTURE_SCREEN_LOCKED_SUGGESTION,
    })
}

/// Outcome of publishing a captured window screenshot while checking for a
/// concurrent screen lock.
#[derive(Debug)]
pub(crate) enum ScreenshotPublish<T> {
    /// Publication succeeded (or was skipped for observation-only reads); the
    /// caller may now attach or write the screenshot bytes.
    Published(T),
    /// The session locked before publication completed; withhold the frame
    /// instead of failing the entire `get_window_state` call so the
    /// accessibility tree stays valid.
    WithheldLocked(anyhow::Error),
}

/// Publish a captured window screenshot before any caller writes it to disk,
/// converting a `screen_locked` refusal into
/// [`ScreenshotPublish::WithheldLocked`] while propagating all other errors.
pub(crate) fn publish_or_withhold_locked_screenshot<T>(
    publish: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<ScreenshotPublish<T>> {
    match publish() {
        Ok(published) => Ok(ScreenshotPublish::Published(published)),
        Err(error) if is_screen_locked_error(&error) => {
            Ok(ScreenshotPublish::WithheldLocked(error))
        }
        Err(error) => Err(error),
    }
}

/// Convert a lock-refusal error string into a structured [`ToolResult`], or
/// return `None` if `text` is not a screen-lock refusal.
pub(crate) fn refusal_from_message(text: &str) -> Option<ToolResult> {
    if is_screen_locked_message(text) {
        return Some(screen_locked_result(text.to_owned()));
    }
    if text.starts_with(LOCK_UNKNOWN_PREFIX) {
        return Some(lock_unknown_result(text.to_owned()));
    }
    None
}

/// Convert a lock-refusal `anyhow::Error` into a structured [`ToolResult`].
pub(crate) fn refusal_from_error(error: &anyhow::Error) -> Option<ToolResult> {
    refusal_from_message(&error.to_string())
}

fn check_admission(
    scope: LockScope,
    locked: &LockState,
    focused: Option<bool>,
) -> Option<ToolResult> {
    let Err(error) = admit(scope, locked, focused) else {
        return None;
    };
    Some(refusal_from_error(&error).unwrap_or_else(|| ToolResult::error(error.to_string())))
}

/// Guard isolated input at tool entry, including nested script calls.
pub(crate) struct ScreenLockGuardTool<T: Tool> {
    inner: T,
}

impl<T: Tool> ScreenLockGuardTool<T> {
    pub(crate) fn new(inner: T) -> Self {
        Self { inner }
    }

    pub(crate) async fn invoke_with_check<F, Fut>(&self, args: Value, probe: F) -> ToolResult
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = LockState> + Send,
    {
        let scope = scope_for_args(&args);
        if scope.needs_probe() {
            if let Some(refusal) = check_admission(scope, &probe().await, None) {
                return refusal;
            }
        }
        self.inner.invoke(args).await
    }
}

#[async_trait]
impl<T: Tool> Tool for ScreenLockGuardTool<T> {
    fn def(&self) -> &ToolDef {
        self.inner.def()
    }

    fn has_independent_input_lane(&self, args: &Value) -> bool {
        self.inner.has_independent_input_lane(args)
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        self.inner
            .protected_resource_ownership(adapter_id, args)
            .await
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, ProtectedResourceScopeError> {
        self.inner.protected_resource_scope(adapter_id, args).await
    }

    async fn validate_protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), ProtectedResourceScopeError> {
        self.inner
            .validate_protected_resource_scope(adapter_id, args, approved_scope)
            .await
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        #[cfg(target_os = "linux")]
        {
            self.invoke_with_check(args, || async {
                match cua_driver_core::desktop_state::spawn_blocking(
                    crate::interaction::facts::locked,
                )
                .await
                {
                    Ok(state) => state,
                    Err(err) => LockState::Unknown(format!("lock check task failed: {err}")),
                }
            })
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.inner.invoke(args).await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, OnceLock,
    };

    use super::*;
    use cua_driver_core::security_prompt::PromptInput;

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
    fn admit_enforces_locked_unknown_and_unavailable_rules() {
        let locked = LockState::Locked("screensaver active".into());
        let unknown = LockState::Unknown("probe timed out".into());
        let unavailable = LockState::Unavailable("no source".into());

        for scope in [
            LockScope::WindowInput,
            LockScope::TargetBoundInput,
            LockScope::DesktopInput,
            LockScope::Capture,
        ] {
            let err = admit(scope, &locked, Some(true)).unwrap_err().to_string();
            assert!(err.starts_with("screen_locked:"), "{err}");
            admit(scope, &LockState::Unlocked, Some(false)).unwrap();
        }

        // Unknown (owned lock source failed/timed out) refuses every input scope,
        // even when X11 focus was read back as true.
        for scope in [
            LockScope::WindowInput,
            LockScope::TargetBoundInput,
            LockScope::DesktopInput,
        ] {
            let err = admit(scope, &unknown, Some(true)).unwrap_err().to_string();
            assert!(
                err.starts_with("foreground_unavailable: the lock state is unknown"),
                "{scope:?}: {err}"
            );
        }
        admit(LockScope::Capture, &unknown, None).unwrap();

        // Unavailable (headless / unsupported compositor) keeps legacy rules.
        admit(LockScope::WindowInput, &unavailable, Some(true)).unwrap();
        assert_eq!(
            admit(LockScope::WindowInput, &unavailable, Some(false))
                .unwrap_err()
                .to_string(),
            "foreground_unavailable: the lock state is unknown (no source) and the target's focus was not read back"
        );
        assert!(admit(LockScope::WindowInput, &unavailable, None).is_err());
        admit(LockScope::TargetBoundInput, &unavailable, None).unwrap();
        admit(LockScope::DesktopInput, &unavailable, None).unwrap();
        admit(LockScope::Capture, &unavailable, None).unwrap();
    }

    #[test]
    fn scope_for_args_classifies_desktop_and_window_calls() {
        assert_eq!(
            scope_for_args(&json!({"scope": "desktop"})),
            LockScope::DesktopInput
        );
        assert_eq!(
            scope_for_args(&json!({"target": {"kind": "desktop"}})),
            LockScope::DesktopInput
        );
        assert_eq!(
            scope_for_args(&json!({"coordinate_frame": "desktop"})),
            LockScope::DesktopInput
        );
        assert_eq!(
            scope_for_args(&json!({"coordinate_frame": "desktop", "pid": 42})),
            LockScope::TargetBoundInput
        );
        assert_eq!(
            scope_for_args(&json!({"pid": 42, "window_id": 7})),
            LockScope::TargetBoundInput
        );
    }

    #[test]
    fn refusal_from_message_matches_only_lock_refusals() {
        let locked = refusal_from_message("screen_locked: active").unwrap();
        assert_eq!(locked.is_error, Some(true));
        let structured = locked.structured_content.unwrap();
        assert_eq!(structured["code"], "screen_locked");
        assert_eq!(structured["effect"], "refused");

        let unknown =
            refusal_from_message("foreground_unavailable: the lock state is unknown (timeout)")
                .unwrap();
        assert_eq!(
            unknown.structured_content.unwrap()["code"],
            "foreground_unavailable"
        );

        assert!(refusal_from_message("screen_locked_other: nope").is_none());
        assert!(refusal_from_message("foreground_unavailable: window lost focus").is_none());
    }

    struct CountingTool {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn def(&self) -> &ToolDef {
            static DEF: OnceLock<ToolDef> = OnceLock::new();
            DEF.get_or_init(|| ToolDef {
                name: "counting_input".into(),
                description: "test".into(),
                input_schema: json!({"type": "object"}),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            })
        }

        async fn invoke(&self, _args: Value) -> ToolResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            ToolResult::text("sent")
        }
    }

    #[tokio::test]
    async fn only_direct_host_input_skips_the_lock_probe() {
        use cua_driver_core::desktop_state::DesktopMode;
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = ScreenLockGuardTool::new(CountingTool {
            calls: calls.clone(),
        });
        let request = json!({"delivery_mode": "foreground", "window_id": 2});
        let refused = guard
            .invoke_with_check(request.clone(), || async {
                LockState::Locked("locked".into())
            })
            .await;
        assert_eq!(refused.structured_content.unwrap()["code"], "screen_locked");
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        DesktopMode::Foreground
            .scope(async {
                for args in [request, json!({"scope": "desktop"})] {
                    guard
                        .invoke_with_check(args, || async { panic!("direct input probed lock") })
                        .await;
                }
                assert!(!LockScope::WindowInput.needs_probe());
                assert!(LockScope::Capture.needs_probe());
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(LockScope::WindowInput.needs_probe());
    }

    #[tokio::test]
    async fn guard_blocks_locked_and_unknown_even_in_unrestricted_mode() {
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = ScreenLockGuardTool::new(CountingTool {
            calls: calls.clone(),
        });

        let mut unrestricted = json!({"pid": 1, "window_id": 2, "text": "hi"});
        PromptInput::Allow.stamp(&mut unrestricted);
        let refused = guard
            .invoke_with_check(unrestricted, || async {
                LockState::Locked("org.gnome.ScreenSaver active".into())
            })
            .await;
        assert_eq!(refused.is_error, Some(true));
        assert_eq!(refused.structured_content.unwrap()["code"], "screen_locked");
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let unknown = guard
            .invoke_with_check(json!({"pid": 1, "window_id": 2}), || async {
                LockState::Unknown("probe timed out".into())
            })
            .await;
        assert_eq!(unknown.is_error, Some(true));
        assert_eq!(
            unknown.structured_content.unwrap()["code"],
            "foreground_unavailable"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let ok_unlocked = guard
            .invoke_with_check(json!({"pid": 1}), || async { LockState::Unlocked })
            .await;
        assert_ne!(ok_unlocked.is_error, Some(true));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let ok_headless = guard
            .invoke_with_check(json!({"pid": 1}), || async {
                LockState::Unavailable("no bus".into())
            })
            .await;
        assert_ne!(ok_headless.is_error, Some(true));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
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

    #[test]
    fn capture_fallback_stops_on_screen_locked_and_retries_other_errors() {
        use std::cell::Cell;

        let fallback_calls = Cell::new(0usize);
        let locked = admit(
            LockScope::Capture,
            &LockState::Locked("org.gnome.ScreenSaver active".into()),
            None,
        )
        .unwrap_err();
        let err = capture_with_lock_preserving_fallback(
            || Err::<&str, _>(locked),
            || {
                fallback_calls.set(fallback_calls.get() + 1);
                Ok("fallback-frame")
            },
        )
        .unwrap_err();
        assert_eq!(fallback_calls.get(), 0, "must not fall back when locked");
        assert!(is_screen_locked_error(&err));

        let recovered = capture_with_lock_preserving_fallback(
            || Err::<&str, _>(anyhow::anyhow!("window rectangle lies outside screen")),
            || {
                fallback_calls.set(fallback_calls.get() + 1);
                Ok("fallback-frame")
            },
        )
        .unwrap();
        assert_eq!(recovered, "fallback-frame");
        assert_eq!(fallback_calls.get(), 1);
    }

    #[test]
    fn publish_or_withhold_preserves_tree_contract_on_lock_and_propagates_other_errors() {
        use cua_driver_contract::{ToolOutput, WindowStateOutput};

        let locked = admit(
            LockScope::Capture,
            &LockState::Locked("org.gnome.ScreenSaver active".into()),
            None,
        )
        .unwrap_err();
        let outcome =
            publish_or_withhold_locked_screenshot(|| Err::<Option<String>, _>(locked)).unwrap();
        let withheld = match outcome {
            ScreenshotPublish::WithheldLocked(err) => err,
            ScreenshotPublish::Published(_) => panic!("expected WithheldLocked"),
        };

        // Simulate a get_window_state response that keeps its AT-SPI tree intact
        // while omitting the stale screenshot.
        let payload = window_screenshot_error_payload(0x2a, &withheld);
        assert_eq!(payload["code"], "screen_locked");
        assert_eq!(payload["window_id"], 0x2a);
        assert!(payload["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("screen_locked:")));
        assert!(payload["suggestion"]
            .as_str()
            .is_some_and(|s| s.contains("Unlock")));

        let structured = json!({
            "pid": 1234,
            "window_id": 0x2a,
            "element_count": 1,
            "returned_element_count": 1,
            "total_element_count": 1,
            "elements": [{
                "element_index": 0,
                "role": "label",
                "depth": 0,
                "label": "Count: 505",
                "enabled": true,
            }],
            "elements_complete": true,
            "tree_markdown": "- [0] label \"Count: 505\"\n",
            "screenshot_frame_valid": false,
            "screenshot_error": payload,
        });
        let parsed: WindowStateOutput = serde_json::from_value(structured.clone()).unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.screenshot_frame_valid, Some(false));
        assert!(parsed.screenshot_width.is_none());
        assert!(parsed.screenshot_height.is_none());
        assert!(parsed.screenshot_file_path.is_none());
        assert_eq!(parsed.element_count, Some(1));
        assert_eq!(structured["elements"][0]["label"], "Count: 505");

        // Ordinary publish failures propagate as Err instead of being withheld.
        let other = publish_or_withhold_locked_screenshot(|| {
            Err::<Option<String>, _>(anyhow::anyhow!("invalid capture binding"))
        })
        .unwrap_err();
        assert!(!is_screen_locked_error(&other));

        let published =
            publish_or_withhold_locked_screenshot(|| Ok(Some("cap-1".to_owned()))).unwrap();
        assert!(matches!(
            published,
            ScreenshotPublish::Published(Some(ref id)) if id == "cap-1"
        ));
    }
}
