// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows-specific environment probes used by `cua-driver doctor`.
//!
//! These are read-only checks against the process environment + Win32 APIs.
//! They never block, never touch the network, and never mutate state — they
//! exist purely so `doctor` can report a structured snapshot of "is this
//! process actually able to drive GUIs on this host".
//!
//! ## Why the session-id probe matters
//!
//! Window-driving tools (`list_windows`, `click`, `type_text`, `get_window_state`,
//! `get_desktop_state`) all bottom out in Win32 APIs that are scoped to the
//! calling process's WindowStation + Desktop. A process that lives in
//! Session 0 (services) — which is where Windows lands all SSH-launched
//! processes by default — has no attached interactive desktop, so
//! `EnumWindows` / `GetForegroundWindow` / `PrintWindow` silently return
//! empty results. That looks like the tools are broken; they aren't. The
//! session probe surfaces this misconfiguration directly so users know to
//! re-run from an interactive logon (RDP, console, or a scheduled task in
//! the user's session) instead of debugging a non-bug.

#[cfg(target_os = "windows")]
use windows::Win32::Foundation::HANDLE;
#[cfg(target_os = "windows")]
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
#[cfg(target_os = "windows")]
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW,
    OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
#[cfg(target_os = "windows")]
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
#[cfg(target_os = "windows")]
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

/// Snapshot of the desktop context visible to the calling process.
#[derive(Debug, Clone)]
pub struct DesktopState {
    pub session_id: Option<u32>,
    pub has_process_window_station: bool,
    pub process_window_station_error: Option<String>,
    pub thread_desktop_name: Option<String>,
    pub thread_desktop_error: Option<String>,
    pub input_desktop_name: Option<String>,
    pub input_desktop_error: Option<String>,
    pub foreground_hwnd: Option<usize>,
}

impl DesktopState {
    /// True when the session input desktop is the normal user desktop.
    pub fn input_desktop_is_default(&self) -> bool {
        self.input_desktop_name
            .as_deref()
            .map(|name| name.eq_ignore_ascii_case("Default"))
            .unwrap_or(false)
    }

    pub fn has_foreground_window(&self) -> bool {
        self.foreground_hwnd.is_some()
    }

    pub fn summary(&self) -> String {
        fn describe(name: &Option<String>, error: &Option<String>) -> String {
            match (name, error) {
                (Some(name), _) => name.clone(),
                (None, Some(error)) => format!("error({error})"),
                (None, None) => "unknown".to_owned(),
            }
        }

        let session = self
            .session_id
            .map(|sid| sid.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        let window_station = if self.has_process_window_station {
            "attached".to_owned()
        } else {
            describe(&None, &self.process_window_station_error)
        };
        let thread_desktop = describe(&self.thread_desktop_name, &self.thread_desktop_error);
        let input_desktop = describe(&self.input_desktop_name, &self.input_desktop_error);
        let foreground = self
            .foreground_hwnd
            .map(|hwnd| format!("0x{hwnd:x}"))
            .unwrap_or_else(|| "0".to_owned());

        format!(
            "session={session}; window_station={window_station}; \
             thread_desktop={thread_desktop}; input_desktop={input_desktop}; \
             foreground_hwnd={foreground}"
        )
    }
}

/// Session ID of the calling process via `ProcessIdToSessionId`.
///
/// Returns `None` only when the API call itself fails — a healthy process
/// always has a session id, even if it's `0` (services session).
#[cfg(target_os = "windows")]
pub fn current_session_id() -> Option<u32> {
    unsafe {
        let pid = GetCurrentProcessId();
        let mut sid: u32 = 0;
        if ProcessIdToSessionId(pid, &mut sid).is_ok() {
            Some(sid)
        } else {
            None
        }
    }
}

#[cfg(target_os = "windows")]
unsafe fn desktop_name(handle: HDESK) -> Result<String, String> {
    let mut buf = vec![0u16; 256];
    let mut needed = 0u32;
    GetUserObjectInformationW(
        HANDLE(handle.0),
        UOI_NAME,
        Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
        (buf.len() * std::mem::size_of::<u16>()) as u32,
        Some(&mut needed),
    )
    .map_err(|e| format!("{e}"))?;

    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Ok(String::from_utf16_lossy(&buf[..end]))
}

/// Lock and UAC screens switch away from the interactive input desktop.
/// Access denied is the normal observation for a non-elevated caller during
/// a transition to the secure desktop. Never treat it as unlocked.
#[cfg(target_os = "windows")]
pub(crate) fn lock_state() -> cua_driver_core::screen_lock::LockState {
    use cua_driver_core::screen_lock::LockState;
    let state = desktop_state();
    if state.session_id == Some(0) || !state.has_process_window_station {
        return LockState::Unavailable("no interactive window station".into());
    }
    if state.input_desktop_is_default() {
        LockState::Unlocked
    } else {
        LockState::Locked("the interactive input desktop is locked or inaccessible".into())
    }
}

#[cfg(target_os = "windows")]
pub fn desktop_state() -> DesktopState {
    unsafe {
        let session_id = current_session_id();
        let (has_process_window_station, process_window_station_error) =
            match GetProcessWindowStation() {
                Ok(h) if !h.0.is_null() => (true, None),
                Ok(_) => (
                    false,
                    Some("GetProcessWindowStation returned null".to_owned()),
                ),
                Err(e) => (false, Some(format!("GetProcessWindowStation: {e}"))),
            };

        let (thread_desktop_name, thread_desktop_error) =
            match GetThreadDesktop(GetCurrentThreadId()) {
                Ok(h) => match desktop_name(h) {
                    Ok(name) => (Some(name), None),
                    Err(e) => (None, Some(format!("GetThreadDesktop name: {e}"))),
                },
                Err(e) => (None, Some(format!("GetThreadDesktop: {e}"))),
            };

        let (input_desktop_name, input_desktop_error) =
            match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
                Ok(h) => {
                    let name = desktop_name(h);
                    let _ = CloseDesktop(h);
                    match name {
                        Ok(name) => (Some(name), None),
                        Err(e) => (None, Some(format!("OpenInputDesktop name: {e}"))),
                    }
                }
                Err(e) => (None, Some(format!("OpenInputDesktop: {e}"))),
            };

        let fg = GetForegroundWindow();
        let foreground_hwnd = (!fg.0.is_null()).then_some(fg.0 as usize);

        DesktopState {
            session_id,
            has_process_window_station,
            process_window_station_error,
            thread_desktop_name,
            thread_desktop_error,
            input_desktop_name,
            input_desktop_error,
            foreground_hwnd,
        }
    }
}

/// Why this session's desktop can't be seen or driven right now, in words
/// a person can act on. `None` when it can (or when the cause is unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopUnavailable {
    /// The Remote Desktop session is disconnected: Windows draws nothing.
    Disconnected,
    /// The input desktop is unnamed, inaccessible, or different from Default.
    InputDesktopUnavailable,
}

impl DesktopUnavailable {
    /// The sentence a remote viewer or agent sees.
    pub fn message(self) -> &'static str {
        match self {
            Self::Disconnected => {
                "This PC's desktop isn't on screen: its Remote Desktop session is disconnected, \
                 so Windows stopped drawing it. Reconnect, or sign in at the PC itself. To leave \
                 a remote PC reachable, end Remote Desktop with \
                 `tscon %sessionname% /dest:console` (as administrator) instead of closing the window."
            }
            Self::InputDesktopUnavailable => {
                "The Windows desktop is unavailable. The PC may be locked or showing a secure \
                 prompt such as User Account Control (UAC). Check the screen at the PC, then retry."
            }
        }
    }
}

/// Decides from the session's connect state and its input desktop.
pub fn classify_desktop_unavailable(
    disconnected: bool,
    input_desktop_name: Option<&str>,
) -> Option<DesktopUnavailable> {
    if disconnected {
        return Some(DesktopUnavailable::Disconnected);
    }
    match input_desktop_name {
        Some(name) if name.eq_ignore_ascii_case("Default") => None,
        // Both a lock and a UAC prompt can put Winlogon on screen.
        _ => Some(DesktopUnavailable::InputDesktopUnavailable),
    }
}

/// Whether this process's session is a disconnected Remote Desktop session.
#[cfg(target_os = "windows")]
pub fn session_disconnected() -> bool {
    use windows::core::PWSTR;
    use windows::Win32::System::RemoteDesktop::{
        WTSConnectState, WTSDisconnected, WTSFreeMemory, WTSQuerySessionInformationW,
        WTS_CONNECTSTATE_CLASS, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION,
    };
    unsafe {
        let mut buffer = PWSTR::null();
        let mut bytes = 0u32;
        if WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            WTSConnectState,
            &mut buffer,
            &mut bytes,
        )
        .is_err()
            || buffer.is_null()
        {
            return false;
        }
        let state = if bytes as usize >= std::mem::size_of::<WTS_CONNECTSTATE_CLASS>() {
            *(buffer.0 as *const WTS_CONNECTSTATE_CLASS)
        } else {
            WTS_CONNECTSTATE_CLASS(-1)
        };
        WTSFreeMemory(buffer.0 as *mut std::ffi::c_void);
        state == WTSDisconnected
    }
}

/// Why the desktop can't be captured or driven now (`None`: it can, or the
/// cause is unknown). Called after a capture fails, to say why.
#[cfg(target_os = "windows")]
pub fn desktop_unavailable() -> Option<DesktopUnavailable> {
    let disconnected = session_disconnected();
    let state = desktop_state();
    classify_desktop_unavailable(disconnected, state.input_desktop_name.as_deref())
}

/// Whether the calling process has an attached interactive desktop.
///
/// Two-step check:
///   1. Session id is not `0` (services). SSH-launched Windows processes
///      normally land in Session 0 and cannot drive the user's desktop.
///   2. `GetForegroundWindow()` — returns a non-null HWND when a desktop
///      with a foreground window is actually attached (i.e. an
///      interactive logon session is active, not just a locked screen
///      with no foreground app).
///
/// `Ok(true)` only when both succeed. `Ok(false)` when there is a non-service
/// session with an attached window station but `GetForegroundWindow` returned
/// null (locked desktop or transient state). `Err` when the process is in
/// Session 0 or has no attached window station.
#[cfg(target_os = "windows")]
pub fn interactive_desktop_check() -> Result<bool, String> {
    let state = desktop_state();
    classify_interactive_desktop(&state)
}

#[cfg(target_os = "windows")]
fn classify_interactive_desktop(state: &DesktopState) -> Result<bool, String> {
    match state.session_id {
        Some(0) => return Err("running in Windows Session 0".to_owned()),
        Some(_) => {}
        None => {
            return Err(
                "could not determine the Windows session id; refusing desktop runtime ownership"
                    .to_owned(),
            );
        }
    }
    if !state.has_process_window_station {
        return Err(state
            .process_window_station_error
            .clone()
            .unwrap_or_else(|| "GetProcessWindowStation returned null".to_owned()));
    }
    Ok(state.has_foreground_window())
}

/// Probe whether UI Automation can be activated and read the cached desktop
/// root element without enumerating other windows' providers.
#[cfg(target_os = "windows")]
pub fn ui_automation_available() -> Result<(), String> {
    crate::uia::windows_enum::probe_desktop_availability()
}

pub(crate) const UIA_HEALTH_PROBE_TIMEOUT_PREFIX: &str = "UI Automation health probe exceeded ";
pub(crate) const UIA_HEALTH_PROBE_BUSY_ERROR: &str =
    "UI Automation is busy with an earlier timed-out health probe; window listing still uses Win32.";

#[cfg(any(target_os = "windows", test))]
pub(crate) fn ui_automation_probe_timeout_error(timeout: std::time::Duration) -> String {
    format!(
        "{UIA_HEALTH_PROBE_TIMEOUT_PREFIX}{}ms; UI Automation did not answer in time. Window listing still uses Win32, and targeted UIA tools remain unaffected while this probe is running.",
        timeout.as_millis()
    )
}

/// Whether a UIA probe failure is a bounded timeout or an earlier probe still
/// in flight rather than a failed COM/UIA activation.
pub fn is_degraded_ui_automation_error(err: &str) -> bool {
    err.starts_with(UIA_HEALTH_PROBE_TIMEOUT_PREFIX) || err == UIA_HEALTH_PROBE_BUSY_ERROR
}

// ── Non-Windows stubs so the cua-driver crate can call into us
// unconditionally during compilation on other targets. These never run —
// they exist purely to keep the type-checker happy on macOS / Linux.

#[cfg(not(target_os = "windows"))]
pub fn current_session_id() -> Option<u32> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn desktop_state() -> DesktopState {
    DesktopState {
        session_id: None,
        has_process_window_station: false,
        process_window_station_error: Some("not a Windows host".to_owned()),
        thread_desktop_name: None,
        thread_desktop_error: Some("not a Windows host".to_owned()),
        input_desktop_name: None,
        input_desktop_error: Some("not a Windows host".to_owned()),
        foreground_hwnd: None,
    }
}

#[cfg(not(target_os = "windows"))]
pub fn interactive_desktop_check() -> Result<bool, String> {
    Err("not a Windows host".to_owned())
}

#[cfg(not(target_os = "windows"))]
pub fn ui_automation_available() -> Result<(), String> {
    Err("not a Windows host".to_owned())
}

/// True when `err` is the specific failure shape produced by
/// `CoCreateInstance(CUIAutomation)` running in a non-interactive
/// (Session 0 / service) context where the UI Automation COM server
/// can't be activated. Used by the test below to keep CI matrices that
/// run under SYSTEM from failing on what is an expected outcome.
///
/// We pattern-match on the formatted error string rather than the raw
/// HRESULT because `ui_automation_available` already flattens the COM
/// error to a `String`. The substrings cover the two HRESULTs that
/// surface here in practice — `CO_E_NOTINITIALIZED` (`0x800401F0`) and
/// `REGDB_E_CLASSNOTREG` (`0x80040154`) — plus a generic "not
/// registered" wording the windows crate sometimes emits.
#[cfg(target_os = "windows")]
pub fn is_non_interactive_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("0x800401f0")
        || lower.contains("0x80040154")
        || lower.contains("co_e_notinitialized")
        || lower.contains("regdb_e_classnotreg")
        || lower.contains("class not registered")
        || lower.contains("not been initialized")
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    fn state(session_id: u32, attached: bool, foreground: bool) -> DesktopState {
        DesktopState {
            session_id: Some(session_id),
            has_process_window_station: attached,
            process_window_station_error: (!attached).then(|| "no station".into()),
            thread_desktop_name: None,
            thread_desktop_error: None,
            input_desktop_name: None,
            input_desktop_error: None,
            foreground_hwnd: foreground.then_some(1),
        }
    }

    #[test]
    fn session_zero_is_classified_as_runtime_unavailable() {
        let error = classify_interactive_desktop(&state(0, true, true)).unwrap_err();
        assert!(error.contains("Session 0"));
        assert_eq!(
            classify_interactive_desktop(&state(2, true, true)),
            Ok(true)
        );
        assert_eq!(
            classify_interactive_desktop(&state(2, true, false)),
            Ok(false),
            "a temporarily locked interactive session remains a valid owner"
        );
        let mut unknown = state(2, true, true);
        unknown.session_id = None;
        assert!(
            classify_interactive_desktop(&unknown)
                .unwrap_err()
                .contains("could not determine"),
            "an unclassified process must not be allowed to claim an interactive runtime"
        );
    }

    #[test]
    fn current_session_id_returns_some_on_windows() {
        // ProcessIdToSessionId on the current process must always succeed.
        // The value depends on the runner: an interactive dev box gives
        // `>0`, CI running as SYSTEM gives `0`.
        assert!(current_session_id().is_some());
    }

    #[test]
    fn ui_automation_probe_recognizes_expected_fallbacks() {
        // Other tests in this crate (for example the health report) run the
        // same probe concurrently through the health probe's dedicated
        // single-flight gate, which answers "busy" instead of queueing. Wait
        // for the gate rather than treating a sibling test's probe as a failure.
        let mut result = ui_automation_available();
        for _ in 0..100 {
            match &result {
                Err(e) if e.contains("UI Automation is busy") => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    result = ui_automation_available();
                }
                _ => break,
            }
        }
        if let Err(e) = result {
            // Even on an interactive desktop, a slow provider can exhaust the
            // probe budget. Use the same Win32 fallback classification as doctor.
            let non_interactive = current_session_id() == Some(0) || is_non_interactive_error(&e);
            assert!(
                non_interactive || is_degraded_ui_automation_error(&e),
                "unexpected UI Automation error in an interactive session: {e}",
            );
        }
    }
}

#[cfg(test)]
mod error_classification_tests {
    use std::time::Duration;

    use super::{
        is_degraded_ui_automation_error, ui_automation_probe_timeout_error,
        UIA_HEALTH_PROBE_BUSY_ERROR,
    };

    #[test]
    fn only_bounded_health_probe_failures_are_degraded() {
        assert!(is_degraded_ui_automation_error(
            &ui_automation_probe_timeout_error(Duration::from_secs(4))
        ));
        assert!(is_degraded_ui_automation_error(UIA_HEALTH_PROBE_BUSY_ERROR));
        assert!(UIA_HEALTH_PROBE_BUSY_ERROR.contains("UI Automation is busy"));
        for hard_failure in [
            "CoCreateInstance(CUIAutomation) failed",
            "CoCreateInstance(CUIAutomation) failed: Class not registered (0x80040154)",
            "CreateCacheRequest: 0x8007000E",
            "GetRootElementBuildCache: 0x80004005",
            "UI Automation health worker is unavailable",
            "FindAll(TreeScope_Children): operation timed out",
            "provider is busy",
        ] {
            assert!(
                !is_degraded_ui_automation_error(hard_failure),
                "expected hard failure, not degraded: {hard_failure}"
            );
        }
    }
}

#[cfg(test)]
mod desktop_unavailable_tests {
    use super::{classify_desktop_unavailable, DesktopUnavailable};

    #[test]
    fn a_disconnected_session_says_so_first() {
        assert_eq!(
            classify_desktop_unavailable(true, Some("Default")),
            Some(DesktopUnavailable::Disconnected)
        );
        assert!(DesktopUnavailable::Disconnected.message().contains("tscon"));
    }

    #[test]
    fn an_inaccessible_or_non_default_desktop_does_not_prove_a_lock() {
        for name in [None, Some("Winlogon"), Some("Custom")] {
            let reason = classify_desktop_unavailable(false, name).unwrap();
            assert_eq!(
                reason.message(),
                "The Windows desktop is unavailable. The PC may be locked or showing a secure \
                 prompt such as User Account Control (UAC). Check the screen at the PC, then retry."
            );
        }
    }

    #[test]
    fn the_default_desktop_is_available() {
        assert_eq!(classify_desktop_unavailable(false, Some("Default")), None);
        assert_eq!(classify_desktop_unavailable(false, Some("default")), None);
    }
}
