// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS identity and endpoint evidence for the first-class browser tools.

use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use cua_driver_core::browser::platform::{
    select_isolated_browser_executable, BrowserConsentOutcome, BrowserConsentRequest,
    BrowserForegroundWatch, BrowserPlatform, BrowserVisualAction, BrowserVisualActionKind,
    ExistingProfileSetupOutcome, ExistingProfileSetupRequest, IsolatedBrowserProcess,
    IsolatedLaunchForeground, PrepareAction, PrepareOutcome, PrepareRequest,
};
use cua_driver_core::browser::refusal::{BrowserRefusal, BrowserRefusalCode};
use cua_driver_core::browser::types::{
    BrowserClassification, BrowserEngineFamily, BrowserProcessRole, BrowserProduct,
    EndpointOwnershipMethod, EndpointOwnershipProof, EndpointTransport, NativeOwnershipMethod,
    NativeOwnershipProof, NativeTitleShape, NativeWindowInfo, OwnedEndpoint, ProcessFingerprint,
    Rect,
};
use cua_driver_core::browser::{
    existing_profile_setup_descriptor, fetch_json_version_ws_url, is_firefox,
    loopback_websocket_port, parse_devtools_active_port, BrowserCursorTracker,
};
use serde::Serialize;

const CONSENT_CLEANUP_PASSES: usize = 20;

#[derive(Clone, Debug, Serialize)]
struct ConsentSurfaceEvidence {
    window_id: u32,
    pid: i32,
    bounds: [f64; 4],
}

fn consent_surface_evidence(
    windows: impl IntoIterator<Item = crate::windows::WindowInfo>,
    pid: i32,
) -> Vec<ConsentSurfaceEvidence> {
    let mut surfaces = windows
        .into_iter()
        .filter(|window| {
            window.pid == pid
                && matches!(
                    window.title.as_str(),
                    "Allow remote debugging?" | super::consent_ui::CHINESE_PROMPT
                )
                && window.is_on_screen
                && window.bounds.width > 0.0
                && window.bounds.height > 0.0
        })
        .map(|window| ConsentSurfaceEvidence {
            window_id: window.window_id,
            pid: window.pid,
            bounds: [
                window.bounds.x,
                window.bounds.y,
                window.bounds.width,
                window.bounds.height,
            ],
        })
        .collect::<Vec<_>>();
    surfaces.sort_by_key(|surface| surface.window_id);
    surfaces
}

fn visible_consent_surfaces(pid: i32) -> Vec<ConsentSurfaceEvidence> {
    consent_surface_evidence(crate::windows::all_windows(), pid)
}

fn add_consent_cleanup_detail(
    mut error: BrowserRefusal,
    cleanup: serde_json::Value,
) -> BrowserRefusal {
    let prior = error.detail.take();
    error.detail = Some(match prior {
        Some(serde_json::Value::Object(mut detail)) => {
            detail.insert("consent_cleanup".to_owned(), cleanup);
            serde_json::Value::Object(detail)
        }
        Some(cause) => serde_json::json!({
            "cause": cause,
            "consent_cleanup": cleanup,
        }),
        None => serde_json::json!({ "consent_cleanup": cleanup }),
    });
    error
}

fn run_failed_prepare_consent_cleanup<D, R, O, P>(
    error: BrowserRefusal,
    max_passes: usize,
    mut dismiss: D,
    rollback: R,
    mut observe: O,
    mut pause: P,
) -> BrowserRefusal
where
    D: FnMut() -> Result<bool, BrowserRefusal>,
    R: FnOnce(BrowserRefusal) -> BrowserRefusal,
    O: FnMut() -> Vec<ConsentSurfaceEvidence>,
    P: FnMut(),
{
    let mut dismissed_via_ax = false;
    let mut dismiss_error = None;
    match dismiss() {
        Ok(dismissed) => dismissed_via_ax |= dismissed,
        Err(error) => dismiss_error = Some(error),
    }

    // The retained setup handle is the exact authorization to undo the
    // setting change. Always run it even when consent UI is AX-ambiguous.
    let error = rollback(error);
    let mut retained_surfaces = Vec::new();
    for pass in 0..max_passes {
        match dismiss() {
            Ok(dismissed) => {
                dismissed_via_ax |= dismissed;
                dismiss_error = None;
            }
            Err(error) => dismiss_error = Some(error),
        }
        retained_surfaces = observe();
        if pass + 1 < max_passes {
            pause();
        }
    }

    let status = if !retained_surfaces.is_empty() {
        "retained"
    } else if dismiss_error.is_some() {
        "unverified"
    } else {
        "dismissed"
    };
    add_consent_cleanup_detail(
        error,
        serde_json::json!({
            "status": status,
            "dismissed_via_ax": dismissed_via_ax,
            "retained_surfaces": retained_surfaces,
            "dismiss_error": dismiss_error,
        }),
    )
}

fn run_committed_consent_cleanup<D, C, O, P>(
    max_passes: usize,
    mut dismiss: D,
    cleanup_setup: C,
    mut observe: O,
    mut pause: P,
) -> Result<bool, BrowserRefusal>
where
    D: FnMut() -> Result<bool, BrowserRefusal>,
    C: FnOnce() -> Result<bool, BrowserRefusal>,
    O: FnMut() -> Vec<ConsentSurfaceEvidence>,
    P: FnMut(),
{
    let mut changed = false;
    let mut dismiss_error = None;
    match dismiss() {
        Ok(dismissed) => changed |= dismissed,
        Err(error) => dismiss_error = Some(error),
    }
    let cleanup_result = cleanup_setup();
    let cleanup_error = cleanup_result.as_ref().err().cloned();
    if let Ok(cleaned) = cleanup_result.as_ref() {
        changed |= *cleaned;
    }

    let mut retained_surfaces = Vec::new();
    for pass in 0..max_passes {
        match dismiss() {
            Ok(dismissed) => {
                changed |= dismissed;
                dismiss_error = None;
            }
            Err(error) => dismiss_error = Some(error),
        }
        retained_surfaces = observe();
        if pass + 1 < max_passes {
            pause();
        }
    }

    if !retained_surfaces.is_empty() || dismiss_error.is_some() {
        let mut error = cleanup_error
            .or_else(|| dismiss_error.clone())
            .unwrap_or_else(|| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "remote-debugging cleanup retained browser consent UI",
                )
            });
        error = add_consent_cleanup_detail(
            error,
            serde_json::json!({
                "status": if retained_surfaces.is_empty() { "unverified" } else { "retained" },
                "retained_surfaces": retained_surfaces,
                "dismiss_error": dismiss_error,
            }),
        );
        return Err(error);
    }

    cleanup_result.map(|_| changed)
}

#[derive(Clone)]
pub struct MacOsBrowserPlatform {
    cursor_registry: Arc<crate::cursor::CursorRegistry>,
    browser_cursors: Arc<Mutex<BrowserCursorTracker>>,
}

impl MacOsBrowserPlatform {
    pub fn new(cursor_registry: Arc<crate::cursor::CursorRegistry>) -> Self {
        Self {
            cursor_registry,
            browser_cursors: Arc::new(Mutex::new(BrowserCursorTracker::default())),
        }
    }

    async fn discover_endpoint(
        &self,
        pid: i64,
        existing_profile: bool,
    ) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
        // Profile evidence distinguishes the browser from an inherited host listener.
        let classification = self.classify_browser(pid).await?;
        if let Some(endpoint) = active_port_endpoint_with_relative_fallback(
            pid,
            classification.product_kind,
            !existing_profile,
        )
        .await?
        {
            return Ok(Some(endpoint));
        }
        if existing_profile && classification.product_kind == BrowserProduct::Helium {
            return Ok(None);
        }
        let mut discovered = None;
        for port in loopback_ports_for_pid(pid).await? {
            let Some(ws_url) = browser_websocket_url(port).await else {
                continue;
            };
            if discovered.is_some() {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserBindingAmbiguous,
                    "multiple browser-level DevTools endpoints are owned by the approved process",
                ));
            }
            let endpoint = OwnedEndpoint {
                ws_url,
                http_port: Some(port),
                transport: EndpointTransport::LegacyJsonVersion,
                ownership: EndpointOwnershipProof {
                    method: EndpointOwnershipMethod::ListeningSocketPid,
                    owner_pid: pid,
                    listener_pid: None,
                    detail: Some("lsof loopback listener owner plus /json/version".to_owned()),
                },
            };
            if !existing_profile {
                return Ok(Some(endpoint));
            }
            discovered = Some(endpoint);
        }
        Ok(discovered)
    }
}

impl Default for MacOsBrowserPlatform {
    fn default() -> Self {
        Self::new(Arc::new(crate::cursor::CursorRegistry::new()))
    }
}

/// Number of live [`SelfActivationGuard`]s. Setup reads it to choose the
/// background routes.
static GUARDED_ATTACHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether an attach or cleanup is running under [`SelfActivationGuard`]: the
/// setup then uses its background routes.
pub(crate) fn guarded_attach_active() -> bool {
    GUARDED_ATTACHES.load(std::sync::atomic::Ordering::SeqCst) > 0
}

/// Whether a background existing-profile attach may run under the guard: for
/// a window on another Space, or one shown on the user's Space. Chrome brings
/// a minimized or hidden window back on screen to open the setup tab.
fn guarded_attach_allowed(view: Option<crate::windows::WindowSpaceView>) -> bool {
    view.is_some_and(|view| match view.on_current_space {
        Some(true) => view.is_on_screen,
        Some(false) => true,
        None => false,
    })
}

/// While alive, reverts every self-activation of `pid` within milliseconds:
/// gives the user's exact key window front and key status back, re-keys it
/// if key status stayed with Chrome, and puts it back above Chrome's window
/// if Chrome lifted it. It holds off while the driver's own foreground or
/// background-key turns run, so it never undoes the driver's input.
struct SelfActivationGuard {
    stop: Arc<std::sync::atomic::AtomicBool>,
    watch: Option<std::thread::JoinHandle<()>>,
    /// Set when the watch saw the browser come forward on its own and put
    /// the user's window back.
    came_forward: Arc<std::sync::atomic::AtomicBool>,
}

impl SelfActivationGuard {
    fn start(pid: i32) -> Self {
        GUARDED_ATTACHES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let came_forward = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (flag, seen) = (stop.clone(), came_forward.clone());
        let user_front = crate::apps::frontmost_pid().filter(|front| *front != pid);
        let watch = std::thread::spawn(move || {
            if let Some(front) = user_front {
                watch_self_activation(
                    pid,
                    front,
                    &flag,
                    &seen,
                    None,
                    crate::focus_arbiter::UndoWatch::arm(),
                    true,
                );
            }
        });
        Self {
            stop,
            watch: Some(watch),
            came_forward,
        }
    }
}

impl BrowserForegroundWatch for SelfActivationGuard {
    fn finish(self: Box<Self>) -> bool {
        let came_forward = self.came_forward.clone();
        // Drop joins the watch, so a revert it was making is counted.
        drop(self);
        came_forward.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for SelfActivationGuard {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(watch) = self.watch.take() {
            let _ = watch.join();
        }
        GUARDED_ATTACHES.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

const ISOLATED_LAUNCH_GUARD_WINDOW: Duration = Duration::from_millis(2800);
const ISOLATED_LAUNCH_GUARD_SLICE: Duration = Duration::from_millis(10);

struct SelfActivationRestore<'a> {
    attempted: &'a std::sync::atomic::AtomicBool,
    restored: &'a std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct IsolatedLaunchGuardState {
    stop: std::sync::atomic::AtomicBool,
    attempted_restore: std::sync::atomic::AtomicBool,
    stood_down: std::sync::atomic::AtomicBool,
    deadline_reached: std::sync::atomic::AtomicBool,
    came_forward: Arc<std::sync::atomic::AtomicBool>,
    restored: Arc<std::sync::atomic::AtomicBool>,
}

fn isolated_launch_foreground_report(
    state: &IsolatedLaunchGuardState,
    prior_front: Option<i32>,
    watch_armed: bool,
    current_front: impl FnOnce() -> Option<i32>,
) -> IsolatedLaunchForeground {
    use std::sync::atomic::Ordering;
    let came_forward = state.came_forward.load(Ordering::SeqCst);
    let attempted_restore = state.attempted_restore.load(Ordering::SeqCst);
    let restored = state.restored.load(Ordering::SeqCst);
    let stood_down = state.stood_down.load(Ordering::SeqCst);
    let deadline_reached = state.deadline_reached.load(Ordering::SeqCst);
    let restored_frontmost = if restored {
        true
    } else if attempted_restore && !stood_down && prior_front.is_some() {
        current_front() == prior_front
    } else {
        false
    };
    let may_restore = !stood_down && (deadline_reached || watch_armed);
    IsolatedLaunchForeground {
        came_forward: came_forward || restored_frontmost,
        restored_frontmost,
        may_restore,
    }
}

struct GuardedIsolatedBrowserChild {
    child: std::process::Child,
    state: Arc<IsolatedLaunchGuardState>,
    prior_front: Option<i32>,
    watch: Option<crate::focus_arbiter::UndoWatch>,
}

impl IsolatedBrowserProcess for GuardedIsolatedBrowserChild {
    fn id(&self) -> u32 {
        self.child.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.state
                .stop
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(status)
    }

    fn kill(&mut self) -> std::io::Result<()> {
        self.state
            .stop
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.child.kill()
    }

    fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait();
        self.state
            .stop
            .store(true, std::sync::atomic::Ordering::SeqCst);
        status
    }

    fn finish_launch_foreground(&mut self, _runtime_pid: Option<i64>) -> IsolatedLaunchForeground {
        isolated_launch_foreground_report(
            &self.state,
            self.prior_front,
            self.watch.as_ref().is_none_or(|watch| watch.is_armed()),
            crate::input::skylight::front_process_pid,
        )
    }
}

impl Drop for GuardedIsolatedBrowserChild {
    fn drop(&mut self) {
        self.state
            .stop
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

fn watch_self_activation(
    pid: i32,
    front: i32,
    stop: &std::sync::atomic::AtomicBool,
    came_forward: &std::sync::atomic::AtomicBool,
    restore: Option<SelfActivationRestore<'_>>,
    mut undo: crate::focus_arbiter::UndoWatch,
    rearm: bool,
) {
    use crate::focus_arbiter::{Decision, UndoWatch};
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    // Read before anything happens: after a key loss the user's app may
    // report no focused window.
    let user_key_window = crate::input::skylight::key_window_of_pid(front);
    // A Chrome window the user had placed above their own stays there.
    let above_before = crate::key_focus_guard::target_window_above_front(pid, front);
    let rekey =
        || user_key_window.is_some_and(|wid| crate::input::skylight::return_key_to(front, wid));
    let mut last_rekey = Instant::now();
    let mut last_order_check = Instant::now();
    // With `rearm`, the watch outlives single driver activations and user
    // switches: once the driver or the user has put Chrome in front, it
    // leaves Chrome alone until Chrome is no longer in front, then holds off
    // briefly and re-arms. Without it, the first of those ends the watch.
    let mut quiet_until = Instant::now();
    let mut pending_restore_confirm = false;
    while !stop.load(Ordering::SeqCst) {
        if !undo.is_armed() {
            if !rearm {
                return;
            }
            if crate::input::skylight::front_process_pid() != Some(pid) {
                undo = UndoWatch::arm();
                quiet_until = Instant::now() + Duration::from_millis(400);
            }
        }
        let calm = !crate::input::skylight::foreground_turn_active()
            && !super::setup_ui::BACKGROUND_KEY_TURN.load(Ordering::SeqCst)
            && Instant::now() >= quiet_until;
        if calm {
            let front_now = crate::input::skylight::front_process_pid();
            if front_now == Some(pid) {
                // Not when the user switched to Chrome themselves.
                if undo.decide() == Decision::Undo {
                    came_forward.store(true, Ordering::SeqCst);
                    if !rekey() {
                        crate::key_focus_guard::revert_now(pid, front, &undo);
                    }
                    if let Some(flags) = &restore {
                        flags.attempted.store(true, Ordering::SeqCst);
                        if crate::input::skylight::front_process_pid() == Some(front) {
                            flags.restored.store(true, Ordering::SeqCst);
                            pending_restore_confirm = false;
                        } else {
                            flags.restored.store(false, Ordering::SeqCst);
                            pending_restore_confirm = true;
                        }
                    }
                } else {
                    pending_restore_confirm = false;
                    if let Some(flags) = &restore {
                        flags.restored.store(false, Ordering::SeqCst);
                    }
                }
                last_rekey = Instant::now();
            } else if front_now == Some(front) {
                if pending_restore_confirm {
                    if let Some(flags) = &restore {
                        flags.restored.store(true, Ordering::SeqCst);
                    }
                    pending_restore_confirm = false;
                }
                if !above_before
                    && last_order_check.elapsed() >= Duration::from_millis(20)
                    && {
                        last_order_check = Instant::now();
                        crate::key_focus_guard::target_window_above_front(pid, front)
                    }
                    && undo.is_armed()
                {
                    // Chrome orders its window front a few ms after it
                    // activates itself.
                    came_forward.store(true, Ordering::SeqCst);
                    rekey();
                    let order_restored =
                        if crate::key_focus_guard::target_window_above_front(pid, front) {
                            crate::key_focus_guard::restore_order_now(pid, front, &undo)
                        } else {
                            true
                        };
                    if let Some(flags) = &restore {
                        flags.attempted.store(true, Ordering::SeqCst);
                        flags.restored.store(order_restored, Ordering::SeqCst);
                    }
                } else if crate::input::skylight::key_focus_pid() != Some(front)
                    && last_rekey.elapsed() >= Duration::from_millis(30)
                    && undo.is_armed()
                {
                    // In front again, but key status stayed with Chrome.
                    rekey();
                    last_rekey = Instant::now();
                }
            } else {
                pending_restore_confirm = false;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

impl BrowserForegroundWatch for crate::focus_steal::ActivationRecord {
    fn finish(self: Box<Self>) -> bool {
        self.seen()
    }
}

/// Bring `previous_pid` back to the front when `browser_pid` is in front.
/// Leaves things alone when some other app took the front in the meantime.
fn restore_front_app_if_browser_front(previous_pid: i64, browser_pid: i64) -> bool {
    let (Ok(previous), Ok(browser)) = (i32::try_from(previous_pid), i32::try_from(browser_pid))
    else {
        return false;
    };
    if previous == browser || crate::apps::frontmost_pid() != Some(browser) {
        return false;
    }
    crate::apps::reactivate_app(previous)
}

pub(crate) fn is_chromium(name: &str, bundle_id: &str) -> bool {
    // "dia" alone also names unrelated apps, so Dia matches by bundle id only.
    if browser_product(name, bundle_id) == BrowserProduct::Dia {
        return true;
    }
    let value = format!("{name} {bundle_id}").to_ascii_lowercase();
    let products = [
        "chrome", "chromium", "electron", "brave", "edge", "vivaldi", "opera", "arc", "thorium",
        "iridium", "yandex", "helium",
    ];
    value
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| products.contains(&token))
}

fn browser_product(name: &str, bundle_id: &str) -> BrowserProduct {
    let name = name.to_ascii_lowercase();
    let bundle_id = bundle_id.to_ascii_lowercase();
    if bundle_id == "net.imput.helium"
        || bundle_id.starts_with("net.imput.helium.helper")
        || name == "helium"
    {
        BrowserProduct::Helium
    } else if bundle_id.starts_with("com.google.chrome") || name == "google chrome" {
        BrowserProduct::GoogleChrome
    } else if bundle_id.starts_with("com.microsoft.edgemac") || name == "microsoft edge" {
        BrowserProduct::MicrosoftEdge
    } else if bundle_id.starts_with("org.chromium.chromium") || name == "chromium" {
        BrowserProduct::Chromium
    } else if bundle_id.starts_with("com.brave.browser") || name == "brave browser" {
        BrowserProduct::Brave
    } else if bundle_id.starts_with("com.vivaldi.vivaldi") || name == "vivaldi" {
        BrowserProduct::Vivaldi
    } else if bundle_id.starts_with("com.operasoftware.opera") || name == "opera" {
        BrowserProduct::Opera
    } else if bundle_id.starts_with("company.thebrowser.browser") || name == "arc" {
        BrowserProduct::Arc
    } else if bundle_id == "company.thebrowser.dia" {
        BrowserProduct::Dia
    } else if bundle_id == "com.apple.safari" || name == "safari" {
        BrowserProduct::Safari
    } else if bundle_id.contains("firefox") || name == "firefox" {
        BrowserProduct::Firefox
    } else if bundle_id.contains("electron") || name == "electron" {
        BrowserProduct::Electron
    } else {
        BrowserProduct::Other
    }
}

fn isolated_browser_candidates() -> Vec<(PathBuf, &'static str, &'static str)> {
    // pid-free launch deliberately supports only vendor-signed system-wide
    // installations. Chromium builds have no stable vendor team identity, so
    // callers can still select one by supplying its already-running pid.
    vec![
        (
            PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            "com.google.Chrome",
            "EQHXZ8M8AV",
        ),
        (
            PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
            "com.microsoft.edgemac",
            "UBF8T346G9",
        ),
        (
            PathBuf::from("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
            "com.brave.Browser",
            "KL8N8XSYF4",
        ),
    ]
}

fn codesign_identity_matches(details: &str, identifier: &str, team_identifier: &str) -> bool {
    let mut observed_identifier = None;
    let mut observed_team = None;
    for line in details.lines() {
        if let Some(value) = line.strip_prefix("Identifier=") {
            observed_identifier = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("TeamIdentifier=") {
            observed_team = Some(value.trim());
        }
    }
    observed_identifier == Some(identifier) && observed_team == Some(team_identifier)
}

fn codesign_verification_args(requirement: &str) -> [&str; 4] {
    // The explicit requirement already pins the Apple anchor, vendor team, and
    // bundle identifier. Bare `--strict` also enables the `sideband` check,
    // which rejects Finder/resource-fork metadata, including the
    // non-removable `com.apple.provenance` attribute that newer macOS releases
    // attach to stock vendor-signed browsers (#4058). Retain sealed-symlink
    // validation without requiring sideband hygiene.
    [
        "--verify",
        "--strict=symlinks",
        "--test-requirement",
        requirement,
    ]
}

fn has_trusted_codesign_identity(
    executable: &std::path::Path,
    identifier: &str,
    team_identifier: &str,
) -> bool {
    let requirement = format!(
        "=anchor apple generic and certificate leaf[subject.OU] = \"{team_identifier}\" and identifier \"{identifier}\""
    );
    let verified = std::process::Command::new("/usr/bin/codesign")
        .args(codesign_verification_args(&requirement))
        .arg(executable)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !verified {
        return false;
    }
    let Ok(details) = std::process::Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=4"])
        .arg(executable)
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    details.status.success()
        && codesign_identity_matches(
            &String::from_utf8_lossy(&details.stderr),
            identifier,
            team_identifier,
        )
}

fn stable_hash(value: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn default_user_data_dir(product: BrowserProduct) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let relative = match product {
        BrowserProduct::GoogleChrome => "Library/Application Support/Google/Chrome",
        BrowserProduct::MicrosoftEdge => "Library/Application Support/Microsoft Edge",
        BrowserProduct::Chromium => "Library/Application Support/Chromium",
        BrowserProduct::Brave => "Library/Application Support/BraveSoftware/Brave-Browser",
        BrowserProduct::Dia => "Library/Application Support/Dia/User Data",
        BrowserProduct::Helium => "Library/Application Support/net.imput.helium",
        _ => return None,
    };
    Some(home.join(relative))
}

fn process_arguments(pid: i64) -> Result<Vec<Vec<u8>>, BrowserRefusal> {
    let pid = libc::pid_t::try_from(pid).map_err(|_| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "browser pid is outside the macOS process-id range",
        )
    })?;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = 0usize;
    let size_result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if size_result != 0 || size < std::mem::size_of::<libc::c_int>() {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingStale,
            format!("browser process {pid} arguments are unavailable"),
        ));
    }
    let mut bytes = vec![0u8; size];
    let read_result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read_result != 0 {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingStale,
            format!("browser process {pid} arguments changed during inspection"),
        ));
    }
    bytes.truncate(size);
    let argc = libc::c_int::from_ne_bytes(
        bytes[..std::mem::size_of::<libc::c_int>()]
            .try_into()
            .expect("c_int byte width"),
    );
    if argc <= 0 {
        return Ok(Vec::new());
    }
    let mut cursor = std::mem::size_of::<libc::c_int>();
    while cursor < bytes.len() && bytes[cursor] != 0 {
        cursor += 1;
    }
    while cursor < bytes.len() && bytes[cursor] == 0 {
        cursor += 1;
    }
    let mut args = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        if cursor >= bytes.len() {
            break;
        }
        let end = bytes[cursor..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|offset| cursor + offset)
            .unwrap_or(bytes.len());
        args.push(bytes[cursor..end].to_vec());
        cursor = end.saturating_add(1);
    }
    Ok(args)
}

fn user_data_dir_from_arguments_with_relative_fallback(
    args: &[Vec<u8>],
    default: Option<PathBuf>,
    allow_relative_fallback: bool,
) -> Result<Option<PathBuf>, BrowserRefusal> {
    use std::os::unix::ffi::OsStringExt;

    let mut directories = Vec::new();
    for (index, arg) in args.iter().enumerate() {
        if let Some(path) = arg.strip_prefix(b"--user-data-dir=") {
            if !path.is_empty() {
                directories.push(PathBuf::from(std::ffi::OsString::from_vec(path.to_vec())));
            }
        } else if arg == b"--user-data-dir" {
            if let Some(path) = args.get(index + 1).filter(|path| !path.is_empty()) {
                directories.push(PathBuf::from(std::ffi::OsString::from_vec(path.clone())));
            }
        }
    }
    directories.sort();
    directories.dedup();
    match directories.as_slice() {
        [] => Ok(default),
        [path] if path.is_absolute() => Ok(Some(path.clone())),
        [_] if allow_relative_fallback => Ok(None),
        [_] => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            "the browser uses a relative --user-data-dir that cannot be attested without its launch working directory",
        )),
        _ => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingAmbiguous,
            "browser process has multiple distinct --user-data-dir arguments",
        )),
    }
}

/// The user-data root `pid` was launched with, from its argv, or the
/// product's default root when argv names none.
pub(super) fn attested_user_data_dir(
    pid: i64,
    product: BrowserProduct,
    allow_relative_fallback: bool,
) -> Result<Option<PathBuf>, BrowserRefusal> {
    let args = process_arguments(pid)?;
    user_data_dir_from_arguments_with_relative_fallback(
        &args,
        default_user_data_dir(product),
        allow_relative_fallback,
    )
}

async fn user_data_dir_for_pid(
    pid: i64,
    product: BrowserProduct,
    allow_relative_fallback: bool,
) -> Result<Option<PathBuf>, BrowserRefusal> {
    tokio::task::spawn_blocking(move || {
        attested_user_data_dir(pid, product, allow_relative_fallback)
    })
    .await
    .map_err(|error| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            format!("browser argument inspection task failed: {error}"),
        )
    })?
}

fn native_browser_window(window: crate::windows::WindowInfo) -> NativeWindowInfo {
    let pid = i64::from(window.pid);
    // Dia titles its windows "<profile>: <tab title>" and truncates them.
    let title_shape = if crate::apps::bundle_id_for_pid(window.pid)
        .is_some_and(|bundle_id| browser_product("", &bundle_id) == BrowserProduct::Dia)
    {
        NativeTitleShape::ProfilePrefixedTruncated
    } else {
        NativeTitleShape::Full
    };
    NativeWindowInfo {
        pid,
        window_id: u64::from(window.window_id),
        title: window.title,
        bounds: Rect::new(
            window.bounds.x,
            window.bounds.y,
            window.bounds.width,
            window.bounds.height,
        ),
        geometry_exact: true,
        ownership: NativeOwnershipProof {
            method: NativeOwnershipMethod::WindowServerOwner,
            owner_pid: pid,
            detail: Some("CGWindow owner pid".to_owned()),
        },
        title_shape,
    }
}

fn exact_browser_surface_ids(
    windows: impl IntoIterator<Item = crate::windows::WindowInfo>,
    pid: i64,
) -> Vec<u64> {
    windows
        .into_iter()
        .filter(|window| {
            i64::from(window.pid) == pid
                && !window.title.trim().is_empty()
                && window.bounds.width > 0.0
                && window.bounds.height > 0.0
        })
        .map(|window| u64::from(window.window_id))
        .collect()
}

async fn process_details(pid: i64) -> Result<(String, String), BrowserRefusal> {
    let output = tokio::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart=", "-o", "comm="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .map_err(|error| {
            cua_driver_core::browser::refusal::inspection_spawn_refusal(
                format!("could not inspect browser process {pid}"),
                "ps",
                Some(pid),
                &error,
            )
        })?;
    if !output.status.success() {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingStale,
            format!("browser process {pid} is no longer available"),
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if text.is_empty() {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingStale,
            format!("browser process {pid} has no process identity"),
        ));
    }
    let split = text
        .char_indices()
        .nth(24)
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    let (started, executable) = text.split_at(split);
    Ok((started.trim().to_owned(), executable.trim().to_owned()))
}

pub(super) fn parse_loopback_lsof_ports(text: &str) -> Vec<u16> {
    let mut ports = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix('n'))
        .filter_map(|address| {
            let (host, port) = address.rsplit_once(':')?;
            let host = host.trim_matches(['[', ']']);
            matches!(host, "127.0.0.1" | "::1" | "localhost")
                .then(|| port.parse::<u16>().ok())
                .flatten()
        })
        .collect::<Vec<_>>();
    ports.sort_unstable();
    ports.dedup();
    ports
}

async fn loopback_ports_for_pid(pid: i64) -> Result<Vec<u16>, BrowserRefusal> {
    let output = tokio::process::Command::new(super::lsof_program())
        .args([
            "-a",
            // Numeric addresses: never block on DNS while enumerating listeners.
            "-n",
            "-p",
            &pid.to_string(),
            "-iTCP",
            "-sTCP:LISTEN",
            "-Fn",
            "-P",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .map_err(|error| {
            cua_driver_core::browser::refusal::inspection_spawn_refusal(
                "could not inspect browser listeners",
                "lsof",
                Some(pid),
                &error,
            )
        })?;
    Ok(parse_loopback_lsof_ports(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// macOS 27 and later answer EPERM when an app without Full Disk Access or a
/// per-app grant reads a protected browser profile folder, root and
/// LaunchAgents included.
const PROFILE_PROTECTION_HINT: &str = "on macOS 27 and later, reading this browser's profile folder needs Full Disk Access or a per-app grant; in System Settings → Privacy & Security → Full Disk Access, click + and choose /Applications/CuaDriver.app, turn its switch on, and restart the daemon, or attach from `cua-driver mcp --direct` in an app that has it";

fn devtools_active_port_read_refusal(error: &std::io::Error) -> BrowserRefusal {
    let message = format!("could not read the browser's DevToolsActivePort file: {error}");
    if error.raw_os_error() != Some(libc::EPERM) {
        return BrowserRefusal::new(BrowserRefusalCode::BrowserRouteUnavailable, message);
    }
    BrowserRefusal::new(
        BrowserRefusalCode::BrowserRouteUnavailable,
        format!("{message}; {PROFILE_PROTECTION_HINT}"),
    )
    .with_detail(serde_json::json!({
        "resource": "browser_profile",
        "os_error": libc::EPERM,
        "hint": PROFILE_PROTECTION_HINT,
    }))
}

async fn active_port_endpoint(
    pid: i64,
    product: BrowserProduct,
) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
    active_port_endpoint_with_relative_fallback(pid, product, false).await
}

async fn active_port_endpoint_with_relative_fallback(
    pid: i64,
    product: BrowserProduct,
    allow_relative_fallback: bool,
) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
    // The Chrome 144+ existing-profile bridge deliberately returns 404 for
    // legacy /json discovery. Its exact browser WebSocket path is instead
    // published in the exact user-data root's DevToolsActivePort file. argv
    // comes from KERN_PROCARGS2 rather than lossy `ps` text.
    let Some(user_data_dir) = user_data_dir_for_pid(pid, product, allow_relative_fallback).await?
    else {
        return Ok(None);
    };
    let text = match tokio::fs::read_to_string(user_data_dir.join("DevToolsActivePort")).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(devtools_active_port_read_refusal(&error)),
    };
    let Some((port, path)) = parse_devtools_active_port(&text) else {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserEndpointOwnerMismatch,
            "the browser's DevToolsActivePort file did not contain one exact browser endpoint",
        ));
    };
    if !loopback_ports_for_pid(pid).await?.contains(&port) {
        return Ok(None);
    }
    Ok(Some(OwnedEndpoint {
        ws_url: format!("ws://127.0.0.1:{port}{path}"),
        http_port: Some(port),
        transport: EndpointTransport::DevToolsActivePort,
        ownership: EndpointOwnershipProof {
            method: EndpointOwnershipMethod::DevtoolsActivePortsFile,
            owner_pid: pid,
            listener_pid: None,
            detail: Some(
                "exact default-profile DevToolsActivePort path plus lsof loopback listener owner"
                    .to_owned(),
            ),
        },
    }))
}

async fn browser_websocket_url(port: u16) -> Option<String> {
    let url = fetch_json_version_ws_url(port).await?;
    (loopback_websocket_port(&url) == Some(port)).then_some(url)
}

#[async_trait]
impl BrowserPlatform for MacOsBrowserPlatform {
    fn isolated_browser_executable(&self) -> Result<String, BrowserRefusal> {
        for (candidate, identifier, team_identifier) in isolated_browser_candidates() {
            let Ok(executable) = select_isolated_browser_executable([candidate]) else {
                continue;
            };
            if has_trusted_codesign_identity(
                std::path::Path::new(&executable),
                identifier,
                team_identifier,
            ) {
                return Ok(executable);
            }
        }
        Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            "no vendor-signed system Chromium executable is available for isolated launch",
        ))
    }

    fn managed_extension_policy(&self, executable: &str) -> Option<String> {
        super::managed_policy::managed_extension_policy(executable)
    }

    fn security_prompt_open(&self) -> bool {
        crate::security_prompt::security_prompt_on_screen()
    }

    fn spawn_isolated_browser(
        &self,
        mut command: std::process::Command,
        _profile: &std::path::Path,
    ) -> Result<Box<dyn IsolatedBrowserProcess>, BrowserRefusal> {
        // Standalone Chromium on macOS calls NSApp.activate during
        // applicationDidFinishLaunching even when spawned directly via
        // std::process::Command with --no-startup-window / background posture.
        // Suppress the child's activations and run a bounded SkyLight
        // self-activation watcher across cold launch so the user's frontmost
        // window keeps key focus and z-order. Only the child is suppressed:
        // it cannot activate before spawn returns its pid.
        let prior_front = crate::apps::frontmost_pid();
        // Armed before spawn, so a driver activation during spawn is not
        // undone.
        let watch = crate::focus_arbiter::UndoWatch::arm();
        let child = command.spawn().map_err(|error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("could not launch an isolated browser process: {error}"),
            )
        })?;
        let state = Arc::new(IsolatedLaunchGuardState::default());
        let mut child_watch = None;
        if let (Some(prior), Ok(child_pid)) = (prior_front, i32::try_from(child.id())) {
            let front_moved = crate::input::skylight::front_process_pid()
                .is_some_and(|front| front != prior && front != child_pid);
            if prior == child_pid || !watch.epoch().is_current() || front_moved {
                state
                    .stood_down
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            } else {
                child_watch = Some(watch.clone());
                let lease = crate::focus_steal::FocusStealPreventer::begin_suppression_for_observed(
                    Some(child_pid),
                    prior,
                    "BrowserPrepare.isolated",
                    watch.clone(),
                    Arc::clone(&state.came_forward),
                    Arc::clone(&state.restored),
                );
                let guard_state = Arc::clone(&state);
                std::thread::spawn(move || {
                    use std::sync::atomic::Ordering;
                    let deadline = std::time::Instant::now() + ISOLATED_LAUNCH_GUARD_WINDOW;
                    let launch_watch = watch.clone();
                    std::thread::scope(|s| {
                        let watch_state = Arc::clone(&guard_state);
                        s.spawn(move || {
                            watch_self_activation(
                                child_pid,
                                prior,
                                &watch_state.stop,
                                &watch_state.came_forward,
                                Some(SelfActivationRestore {
                                    attempted: &watch_state.attempted_restore,
                                    restored: &watch_state.restored,
                                }),
                                watch,
                                false,
                            )
                        });
                        while !guard_state.stop.load(Ordering::SeqCst)
                            && std::time::Instant::now() < deadline
                        {
                            // One-shot: once the driver activates an app or the
                            // watch leaves a change alone, or the user puts a
                            // third app in front, the prior app is no longer
                            // the one to restore.
                            if !launch_watch.is_armed()
                                || crate::input::skylight::front_process_pid()
                                    .is_some_and(|front| front != prior && front != child_pid)
                            {
                                break;
                            }
                            std::thread::sleep(ISOLATED_LAUNCH_GUARD_SLICE);
                        }
                        let stopped = guard_state.stop.load(Ordering::SeqCst);
                        let third_app = crate::input::skylight::front_process_pid()
                            .is_some_and(|front| front != prior && front != child_pid);
                        if !launch_watch.is_armed() || third_app {
                            guard_state.stood_down.store(true, Ordering::SeqCst);
                        } else if !stopped {
                            // Store before `leave()` so a concurrent reader
                            // does not mistake deadline expiry for a user or
                            // driver stand-down.
                            guard_state.deadline_reached.store(true, Ordering::SeqCst);
                        }
                        // Disarm the shared watch first: a restore the
                        // watcher has already started rechecks it before
                        // each step.
                        launch_watch.leave();
                        guard_state.stop.store(true, Ordering::SeqCst);
                        drop(lease);
                    });
                });
            }
        }
        Ok(Box::new(GuardedIsolatedBrowserChild {
            child,
            state,
            prior_front,
            watch: child_watch,
        }))
    }

    fn standalone_trusted_input_background_limitation(&self) -> Option<&'static str> {
        // Measured on Chrome 155 with another app frontmost: CDP
        // Input.dispatchMouseEvent (with and without focus emulation) into a
        // hidden background tab, and into the active tab of a window behind
        // another app, delivered trusted events (isTrusted=true) without
        // changing the frontmost app or raising the browser window, including
        // clicks that focus inputs, buttons, links and selects. The
        // background click route never calls Page.bringToFront or
        // Target.activateTarget.
        None
    }

    fn existing_profile_attach_background_limitation(&self) -> Option<&'static str> {
        // Measured on Chrome 154 (no driver input involved): Chrome activates
        // itself ~50 ms after any new DevTools client connects, to show its
        // "Allow remote debugging?" sheet. Turning the per-instance setting on
        // also activates it: its New Tab action does, and its address bar
        // only navigates on real keystrokes.
        Some(
            "Chrome brings itself to the front to show its \"Allow remote debugging?\" prompt \
             whenever a new DevTools connection opens (sessions then share that one connection), \
             and turning remote debugging on needs Chrome in front",
        )
    }

    fn guard_background_attach(
        &self,
        browser_pid: i64,
        window_id: u64,
    ) -> Option<Box<dyn BrowserForegroundWatch>> {
        let pid = i32::try_from(browser_pid).ok()?;
        let window_id = u32::try_from(window_id).ok()?;
        guarded_attach_allowed(crate::windows::window_space_view_by_id(window_id))
            .then(|| Box::new(SelfActivationGuard::start(pid)) as Box<dyn BrowserForegroundWatch>)
    }

    fn watch_browser_foreground(
        &self,
        browser_pid: i64,
    ) -> Option<Box<dyn BrowserForegroundWatch>> {
        let pid = i32::try_from(browser_pid).ok()?;
        Some(Box::new(crate::focus_steal::ActivationRecord::start(pid)))
    }

    fn frontmost_app_pid(&self) -> Option<i64> {
        crate::apps::frontmost_pid().map(i64::from)
    }

    fn restore_frontmost_app(&self, previous_pid: i64, browser_pid: i64) -> bool {
        restore_front_app_if_browser_front(previous_pid, browser_pid)
    }

    async fn visualize_browser_action(&self, action: BrowserVisualAction) {
        if action.session.is_empty()
            || action.cdp_target_id.is_empty()
            || cua_driver_core::session::is_session_ended(&action.session)
        {
            return;
        }

        let visibility_updates = self.browser_cursors.lock().unwrap().update(
            &action.session,
            action.window_id,
            &action.cdp_target_id,
            action.tab_is_active,
        );
        let cursor_enabled = self
            .cursor_registry
            .get_or_create(&action.session)
            .config
            .enabled;
        for (key, visible) in visibility_updates {
            let enabled = if key == action.session {
                visible && cursor_enabled
            } else {
                visible
                    && self
                        .cursor_registry
                        .get(&key)
                        .is_some_and(|state| state.config.enabled)
            };
            crate::cursor::overlay::send_command(
                key,
                cursor_overlay::OverlayCommand::SetEnabled(enabled),
            );
        }
        if !action.tab_is_active || !cursor_enabled {
            return;
        }
        let (Some(screen_x), Some(screen_y)) = (action.screen_x, action.screen_y) else {
            return;
        };
        if !screen_x.is_finite() || !screen_y.is_finite() {
            return;
        }

        crate::cursor::overlay::send_command(
            action.session.clone(),
            cursor_overlay::OverlayCommand::PinAbove(action.window_id),
        );
        crate::cursor::overlay::animate_cursor_to(action.session.clone(), screen_x, screen_y).await;
        self.cursor_registry
            .update_position(&action.session, screen_x, screen_y);

        if matches!(
            action.kind,
            BrowserVisualActionKind::Click
                | BrowserVisualActionKind::Type
                | BrowserVisualActionKind::RightClick
                | BrowserVisualActionKind::DoubleClick
                | BrowserVisualActionKind::Drag
        ) {
            crate::cursor::overlay::send_command(
                action.session,
                cursor_overlay::OverlayCommand::ClickPulse {
                    x: screen_x,
                    y: screen_y,
                },
            );
        }
    }

    async fn classify_browser(&self, pid: i64) -> Result<BrowserClassification, BrowserRefusal> {
        let (app, fallback_name, fallback_bundle_id, electron_app) =
            tokio::task::spawn_blocking(move || {
                let app = crate::apps::list_running_apps()
                    .into_iter()
                    .find(|app| i64::from(app.pid) == pid);
                let fallback_name = crate::apps::get_app_name_for_pid(pid as i32);
                let fallback_bundle_id = crate::apps::bundle_id_for_pid(pid as i32);
                // Electron apps ship under their own name and bundle id
                // (Obsidian is md.obsidian), so the bundled Electron Framework
                // is what identifies them.
                let electron_app = super::ElectronJs::is_electron(pid as i32);
                (app, fallback_name, fallback_bundle_id, electron_app)
            })
            .await
            .unwrap_or((None, None, None, false));
        let name = app
            .as_ref()
            .map(|app| app.name.as_str())
            .or(fallback_name.as_deref())
            .unwrap_or("");
        let bundle_id = app
            .as_ref()
            .and_then(|app| app.bundle_id.as_deref())
            .or(fallback_bundle_id.as_deref())
            .unwrap_or("");
        let chromium = electron_app || is_chromium(name, bundle_id);
        let webkit = bundle_id == "com.apple.Safari" || name.eq_ignore_ascii_case("Safari");
        let gecko = is_firefox(&format!("{name} {bundle_id}"));
        let product_kind = if electron_app {
            BrowserProduct::Electron
        } else {
            browser_product(name, bundle_id)
        };
        let helper = name.to_ascii_lowercase().contains("helper")
            || bundle_id.to_ascii_lowercase().contains(".helper")
            || process_arguments(pid).ok().is_some_and(|args| {
                args.iter().any(|arg| {
                    arg.starts_with(b"--type=") && arg.get(7..).is_some_and(|kind| !kind.is_empty())
                })
            });
        let process_role = if helper {
            BrowserProcessRole::Helper
        } else if product_kind == BrowserProduct::Electron {
            BrowserProcessRole::EmbeddedApplication
        } else if matches!(
            product_kind,
            BrowserProduct::GoogleChrome
                | BrowserProduct::Chromium
                | BrowserProduct::MicrosoftEdge
                | BrowserProduct::Brave
                | BrowserProduct::Vivaldi
                | BrowserProduct::Opera
                | BrowserProduct::Arc
                | BrowserProduct::Dia
                | BrowserProduct::Helium
        ) {
            BrowserProcessRole::StandaloneConsumer
        } else {
            BrowserProcessRole::Unknown
        };
        Ok(BrowserClassification {
            is_browser: chromium || webkit || gecko,
            engine: if chromium {
                BrowserEngineFamily::Chromium
            } else if webkit {
                BrowserEngineFamily::Webkit
            } else if gecko {
                BrowserEngineFamily::Gecko
            } else {
                BrowserEngineFamily::Unknown
            },
            product_kind,
            product: (!name.is_empty()).then(|| name.to_owned()),
            channel: (process_role == BrowserProcessRole::StandaloneConsumer).then(|| {
                if bundle_id.to_ascii_lowercase().contains("canary") {
                    "canary".to_owned()
                } else if bundle_id.to_ascii_lowercase().contains("beta") {
                    "beta".to_owned()
                } else if bundle_id.to_ascii_lowercase().contains("dev") {
                    "dev".to_owned()
                } else {
                    "stable".to_owned()
                }
            }),
            process_role,
            supports_cdp: chromium,
        })
    }

    async fn native_window(
        &self,
        pid: i64,
        window_id: u64,
    ) -> Result<NativeWindowInfo, BrowserRefusal> {
        let window_id_u32 = u32::try_from(window_id).map_err(|_| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!("window_id {window_id} is outside the macOS window-id range"),
            )
        })?;
        let window = tokio::task::spawn_blocking(move || {
            crate::windows::all_windows()
                .into_iter()
                .find(|window| window.window_id == window_id_u32)
        })
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserBindingStale,
                format!("macOS window {window_id} is no longer available"),
            )
        })?;
        if i64::from(window.pid) != pid {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!("window {window_id} is not owned by pid {pid}"),
            ));
        }
        tokio::task::spawn_blocking(move || native_browser_window(window))
            .await
            .map_err(|error| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    format!("could not read macOS browser window {window_id}: {error}"),
                )
            })
    }

    async fn native_windows(
        &self,
        pid: i64,
    ) -> Result<Option<Vec<NativeWindowInfo>>, BrowserRefusal> {
        tokio::task::spawn_blocking(move || {
            let windows = crate::windows::all_windows();
            let ids = exact_browser_surface_ids(windows.clone(), pid);
            Some(
                windows
                    .into_iter()
                    .filter(|window| ids.contains(&u64::from(window.window_id)))
                    .map(native_browser_window)
                    .collect(),
            )
        })
        .await
        .map_err(|error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("could not enumerate macOS browser windows: {error}"),
            )
        })
    }

    async fn is_only_exact_native_window(
        &self,
        pid: i64,
        window_id: u64,
    ) -> Result<Option<bool>, BrowserRefusal> {
        let windows = tokio::task::spawn_blocking(move || {
            exact_browser_surface_ids(crate::windows::all_windows(), pid)
        })
        .await
        .map_err(|error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("could not enumerate macOS browser windows: {error}"),
            )
        })?;
        Ok(Some(windows.len() == 1 && windows[0] == window_id))
    }

    async fn discover_owned_endpoint(
        &self,
        pid: i64,
    ) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
        self.discover_endpoint(pid, false).await
    }

    async fn discover_existing_profile_endpoint(
        &self,
        pid: i64,
    ) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
        self.discover_endpoint(pid, true).await
    }

    async fn reprove_existing_profile_endpoint(
        &self,
        pid: i64,
        expected_ws_url: &str,
    ) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
        let Some(port) = loopback_websocket_port(expected_ws_url) else {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                "the approved existing-profile endpoint is not loopback-only",
            ));
        };
        if !loopback_ports_for_pid(pid).await?.contains(&port) {
            return Ok(None);
        }
        let classification = self.classify_browser(pid).await?;
        if let Some(endpoint) = active_port_endpoint(pid, classification.product_kind).await? {
            if endpoint.ws_url != expected_ws_url {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                    "the browser's exact DevTools endpoint changed after approval",
                ));
            }
            return Ok(Some(endpoint));
        }
        if classification.product_kind == BrowserProduct::Helium {
            return Ok(None);
        }
        Ok(Some(OwnedEndpoint {
            ws_url: expected_ws_url.to_owned(),
            http_port: Some(port),
            transport: EndpointTransport::LegacyJsonVersion,
            ownership: EndpointOwnershipProof {
                method: EndpointOwnershipMethod::ListeningSocketPid,
                owner_pid: pid,
                listener_pid: None,
                detail: Some("lsof owner of exact approved endpoint".to_owned()),
            },
        }))
    }

    async fn setup_existing_profile_endpoint(
        &self,
        request: ExistingProfileSetupRequest,
    ) -> Result<ExistingProfileSetupOutcome, BrowserRefusal> {
        let descriptor = existing_profile_setup_descriptor(request.browser).ok_or_else(|| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!(
                    "approved existing-profile setup is not implemented for {:?}",
                    request.browser
                ),
            )
        })?;
        let pid = i32::try_from(request.pid).map_err(|_| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the approved browser pid is outside the macOS process-id range",
            )
        })?;
        let window_id = u32::try_from(request.window_id).map_err(|_| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the approved browser window is outside the macOS window-id range",
            )
        })?;
        let listeners_before = loopback_ports_for_pid(request.pid).await?;
        let run_setup = move || async move {
            tokio::task::spawn_blocking(move || super::setup_ui::enable(pid, window_id, descriptor))
                .await
                .map_err(|error| {
                    BrowserRefusal::new(
                        BrowserRefusalCode::BrowserRouteUnavailable,
                        format!(
                            "could not inspect {}'s remote-debugging setup UI: {error}",
                            descriptor.product_name
                        ),
                    )
                })?
        };
        // Under the self-activation guard, the setup's background key turns make
        // Chrome's window key on purpose; the generic focus-steal lease would
        // re-activate the user's app in the middle of them and drop Chrome's
        // input. The guard reverts Chrome's own activations instead.
        let handle = if GUARDED_ATTACHES.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            run_setup().await?
        } else {
            crate::focus_guard::with_focus_suppressed_now(
                Some(pid),
                "browser_prepare.remote_debugging",
                run_setup,
            )
            .await?
        };
        let opened_setup_page = handle.opened_setup_page;
        let enabled_remote_debugging = handle.enabled_remote_debugging;
        let used_bounded_pixel_fallback = handle.used_bounded_pixel_fallback;
        let focused_setup_address_field = handle.focused_setup_address_field;
        let foregrounded_window = handle.foregrounded_window;
        let injected_global_input = handle.injected_global_input;

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let endpoint_result = loop {
            match active_port_endpoint(request.pid, request.browser).await {
                Ok(Some(endpoint)) => break Ok(endpoint),
                Ok(None) => {}
                Err(error) => break Err(error),
            }
            let ports = match loopback_ports_for_pid(request.pid).await {
                Ok(ports) => ports,
                Err(error) => break Err(error),
            };
            let mut endpoints = Vec::new();
            for port in &ports {
                if let Some(ws_url) = browser_websocket_url(*port).await {
                    endpoints.push((*port, ws_url, "lsof owner plus /json/version"));
                }
            }
            if endpoints.is_empty() {
                let correlated = ports
                    .iter()
                    .copied()
                    .filter(|port| !listeners_before.contains(port))
                    .collect::<Vec<_>>();
                if let [port] = correlated.as_slice() {
                    endpoints.push((
                        *port,
                        format!("ws://127.0.0.1:{port}/devtools/browser"),
                        "new PID-owned listener correlated with exact approved setup",
                    ));
                } else if correlated.len() > 1 {
                    break Err(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserBindingAmbiguous,
                        format!(
                            "{} exposed multiple newly correlated PID-owned listeners",
                            descriptor.product_name
                        ),
                    ));
                }
            }
            match endpoints.as_slice() {
                [(port, ws_url, detail)] => {
                    break Ok(OwnedEndpoint {
                        ws_url: ws_url.clone(),
                        http_port: Some(*port),
                        transport: EndpointTransport::LegacyJsonVersion,
                        ownership: EndpointOwnershipProof {
                            method: EndpointOwnershipMethod::ListeningSocketPid,
                            owner_pid: request.pid,
                            listener_pid: None,
                            detail: Some((*detail).to_owned()),
                        },
                    })
                }
                [] if std::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                [] => {
                    break Err(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserRequiresSetup,
                        format!(
                            "{} did not expose a uniquely PID-owned loopback endpoint after the exact setup action",
                            descriptor.product_name
                        ),
                    ))
                }
                _ => {
                    break Err(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserBindingAmbiguous,
                        format!(
                            "{} exposed multiple PID-owned endpoint candidates after the exact setup action",
                            descriptor.product_name
                        ),
                    ))
                }
            }
        };
        let endpoint = match endpoint_result {
            Ok(endpoint) => endpoint,
            Err(error) => {
                let error =
                    tokio::task::spawn_blocking(move || handle.abort(pid, window_id, error))
                        .await
                        .map_err(|join_error| {
                            BrowserRefusal::new(
                                BrowserRefusalCode::BrowserRouteUnavailable,
                                format!("could not roll back browser setup: {join_error}"),
                            )
                        })?;
                return Err(error);
            }
        };
        super::setup_ui::retain_pending(pid, window_id, handle)?;

        Ok(ExistingProfileSetupOutcome {
            opened_setup_page,
            closed_setup_page: false,
            enabled_remote_debugging,
            used_bounded_pixel_fallback,
            focused_setup_address_field,
            foregrounded_window,
            injected_global_input,
            endpoint: Some(endpoint),
        })
    }

    async fn commit_existing_profile_setup(
        &self,
        request: ExistingProfileSetupRequest,
    ) -> Result<bool, BrowserRefusal> {
        let pid = i32::try_from(request.pid).map_err(|_| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the approved browser pid is outside the macOS process-id range",
            )
        })?;
        let window_id = u32::try_from(request.window_id).map_err(|_| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the approved browser window is outside the macOS window-id range",
            )
        })?;
        tokio::task::spawn_blocking(move || super::setup_ui::commit_pending(pid, window_id))
            .await
            .map_err(|error| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    format!("could not commit exact browser setup cleanup: {error}"),
                )
            })?
    }

    fn cleanup_existing_profile_setup(
        &self,
        request: ExistingProfileSetupRequest,
    ) -> Result<bool, BrowserRefusal> {
        let descriptor = existing_profile_setup_descriptor(request.browser).ok_or_else(|| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!(
                    "existing-profile cleanup is not implemented for {:?}",
                    request.browser
                ),
            )
        })?;
        let pid = i32::try_from(request.pid).map_err(|_| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the approved browser pid is outside the macOS process-id range",
            )
        })?;
        let window_id = u32::try_from(request.window_id).map_err(|_| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the approved browser window is outside the macOS window-id range",
            )
        })?;
        // Turning remote debugging back off reopens Chrome's setup page,
        // which brings Chrome to the front; hand the front back afterwards.
        let previous_front = crate::apps::frontmost_pid().filter(|front| *front != pid);
        // The same guarded background routes as the attach, so the cleanup
        // does not bring Chrome forward either.
        let _guard = previous_front
            .filter(|_| guarded_attach_allowed(crate::windows::window_space_view_by_id(window_id)))
            .map(|_| SelfActivationGuard::start(pid));
        let result = run_committed_consent_cleanup(
            CONSENT_CLEANUP_PASSES,
            || super::consent_ui::dismiss(pid, window_id),
            || super::setup_ui::disable(pid, window_id, descriptor),
            || visible_consent_surfaces(pid),
            || std::thread::sleep(Duration::from_millis(100)),
        );
        if let Some(previous) = previous_front {
            restore_front_app_if_browser_front(i64::from(previous), request.pid);
        }
        result
    }

    async fn abort_existing_profile_setup(
        &self,
        request: ExistingProfileSetupRequest,
        error: BrowserRefusal,
    ) -> BrowserRefusal {
        let Ok(pid) = i32::try_from(request.pid) else {
            return error;
        };
        let Ok(window_id) = u32::try_from(request.window_id) else {
            return error;
        };
        tokio::task::spawn_blocking(move || {
            run_failed_prepare_consent_cleanup(
                error,
                CONSENT_CLEANUP_PASSES,
                || super::consent_ui::dismiss(pid, window_id),
                |error| super::setup_ui::abort_pending(pid, window_id, error),
                || visible_consent_surfaces(pid),
                || std::thread::sleep(Duration::from_millis(100)),
            )
        })
        .await
        .unwrap_or_else(|join_error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("could not roll back exact browser setup: {join_error}"),
            )
        })
    }

    async fn dismiss_abandoned_existing_profile_consent(
        &self,
        pid: i64,
        window_id: u64,
    ) -> Result<bool, BrowserRefusal> {
        let (Ok(pid), Ok(window_id)) = (i32::try_from(pid), u32::try_from(window_id)) else {
            return Ok(false);
        };
        tokio::task::spawn_blocking(move || super::consent_ui::dismiss(pid, window_id))
            .await
            .unwrap_or_else(|join_error| {
                Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    format!("could not close the abandoned browser consent prompt: {join_error}"),
                ))
            })
    }

    async fn handle_existing_profile_consent(
        &self,
        request: BrowserConsentRequest,
    ) -> Result<BrowserConsentOutcome, BrowserRefusal> {
        super::consent_ui::handle(request).await
    }

    async fn process_fingerprint(&self, pid: i64) -> Result<ProcessFingerprint, BrowserRefusal> {
        let (started, executable) = process_details(pid).await?;
        Ok(ProcessFingerprint {
            pid,
            start_time: Some(stable_hash(&started)),
            executable: (!executable.is_empty()).then_some(executable),
        })
    }

    async fn prepare_endpoint(
        &self,
        request: PrepareRequest,
    ) -> Result<PrepareOutcome, BrowserRefusal> {
        let Some(pid) = request.pid else {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserRequiresSetup,
                "pid-free isolated launch is handled by shared core",
            ));
        };
        if let Some(endpoint) = self.discover_owned_endpoint(pid).await? {
            return Ok(PrepareOutcome {
                action: PrepareAction::AlreadyPrepared,
                prepared_pid: Some(endpoint.ownership.owner_pid),
                endpoint: Some(endpoint),
                message: "An owned loopback DevTools endpoint is already available.".to_owned(),
                side_effects: Default::default(),
                attachment: None,
            });
        }
        Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserRequiresSetup,
            "No owned endpoint is available. Acting setup is handled by shared core only for a verified driver-owned isolated profile.",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn brave_default_user_data_dir_is_its_brave_software_profile_root() {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        assert_eq!(
            default_user_data_dir(browser_product("Brave Browser", "com.brave.Browser")),
            Some(home.join("Library/Application Support/BraveSoftware/Brave-Browser"))
        );
    }

    fn consent_surface(window_id: u32) -> ConsentSurfaceEvidence {
        ConsentSurfaceEvidence {
            window_id,
            pid: 42,
            bounds: [120.0, 120.0, 520.0, 260.0],
        }
    }

    #[test]
    fn consent_cleanup_evidence_requires_exact_pid_title_visibility_and_bounds() {
        let exact = window(90, 42, "Allow remote debugging?");
        let mut foreign = window(91, 7, "Allow remote debugging?");
        foreign.app_name = "Google Chrome".to_owned();
        let mut hidden = window(92, 42, "Allow remote debugging?");
        hidden.is_on_screen = false;
        let mut empty = window(93, 42, "Allow remote debugging?");
        empty.bounds.width = 0.0;

        let surfaces = consent_surface_evidence(
            [exact, foreign, hidden, empty, window(94, 42, "Unrelated")],
            42,
        );
        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces[0].window_id, 90);
        assert_eq!(surfaces[0].pid, 42);
    }

    #[test]
    fn failed_prepare_cleanup_drains_stacked_and_late_consent_surfaces() {
        let events = std::cell::RefCell::new(Vec::new());
        let mut observations = vec![
            vec![consent_surface(90), consent_surface(91)],
            vec![consent_surface(92)],
            Vec::new(),
            Vec::new(),
        ]
        .into_iter();
        let error = run_failed_prepare_consent_cleanup(
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "prepare failed",
            ),
            4,
            || {
                events.borrow_mut().push("dismiss");
                Ok(false)
            },
            |error| {
                events.borrow_mut().push("rollback");
                error
            },
            || observations.next().unwrap_or_default(),
            || {},
        );

        assert_eq!(
            *events.borrow(),
            ["dismiss", "rollback", "dismiss", "dismiss", "dismiss", "dismiss"]
        );
        assert_eq!(
            error.detail.as_ref().unwrap()["consent_cleanup"]["status"],
            "dismissed"
        );
        assert_eq!(
            error.detail.as_ref().unwrap()["consent_cleanup"]["retained_surfaces"],
            serde_json::json!([])
        );
    }

    #[test]
    fn failed_prepare_cleanup_returns_bounded_evidence_for_retained_surfaces() {
        let mut rollback_calls = 0;
        let error = run_failed_prepare_consent_cleanup(
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "prepare failed",
            ),
            3,
            || {
                Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "ambiguous cancel actions",
                ))
            },
            |error| {
                rollback_calls += 1;
                error
            },
            || vec![consent_surface(90), consent_surface(91)],
            || {},
        );

        assert_eq!(
            rollback_calls, 1,
            "ambiguity must not skip exact setup rollback"
        );
        assert_eq!(
            error.detail.as_ref().unwrap()["consent_cleanup"]["status"],
            "retained"
        );
        assert_eq!(
            error.detail.as_ref().unwrap()["consent_cleanup"]["retained_surfaces"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            error.detail.as_ref().unwrap()["consent_cleanup"]["dismiss_error"]["message"],
            "ambiguous cancel actions"
        );
    }

    #[test]
    fn committed_cleanup_refuses_while_an_unresolved_consent_surface_is_retained() {
        let result = run_committed_consent_cleanup(
            3,
            || Ok(false),
            || Ok(true),
            || vec![consent_surface(90)],
            || {},
        );

        let error = result.expect_err("retained consent UI must retain the core cleanup request");
        assert_eq!(error.code, BrowserRefusalCode::BrowserWrongTargetRefused);
        assert_eq!(
            error.detail.as_ref().unwrap()["consent_cleanup"]["status"],
            "retained"
        );
        assert_eq!(
            error.detail.as_ref().unwrap()["consent_cleanup"]["retained_surfaces"][0]["window_id"],
            90
        );
    }

    #[test]
    fn committed_cleanup_observes_the_full_window_for_late_surfaces() {
        let mut observations = vec![
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![consent_surface(90)],
            Vec::new(),
            Vec::new(),
        ]
        .into_iter();
        let result = run_committed_consent_cleanup(
            6,
            || Ok(false),
            || Ok(true),
            || observations.next().unwrap_or_default(),
            || {},
        );

        assert!(result.unwrap());
    }

    #[test]
    fn chinese_consent_surface_is_retained_without_an_ax_match() {
        let surfaces = consent_surface_evidence(
            [window(79, 42, super::super::consent_ui::CHINESE_PROMPT)],
            42,
        );
        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces[0].window_id, 79);
    }

    #[test]
    fn reported_scan_error_cannot_become_successful_cleanup() {
        let error = run_committed_consent_cleanup(
            1,
            || {
                Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "truncated scan",
                ))
            },
            || Ok(true),
            Vec::new,
            || {},
        )
        .unwrap_err();
        assert_eq!(error.code, BrowserRefusalCode::BrowserWrongTargetRefused);
        assert_eq!(error.message, "truncated scan");
        assert_eq!(
            error.detail.as_ref().unwrap()["consent_cleanup"]["status"],
            "unverified"
        );
        let mut rolled_back = false;
        let error = run_failed_prepare_consent_cleanup(
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserConsentRevoked,
                "original prepare failure",
            ),
            1,
            || {
                Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "truncated scan",
                ))
            },
            |error| {
                rolled_back = true;
                error
            },
            Vec::new,
            || {},
        );
        assert!(rolled_back);
        assert_eq!(error.code, BrowserRefusalCode::BrowserConsentRevoked);
        assert_eq!(error.message, "original prepare failure");
        assert_eq!(
            error.detail.as_ref().unwrap()["consent_cleanup"]["status"],
            "unverified"
        );
    }

    #[test]
    fn isolated_browser_candidates_are_vendor_attested_system_installs() {
        let candidates = isolated_browser_candidates();
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0].1, "com.google.Chrome");
        assert_eq!(candidates[0].2, "EQHXZ8M8AV");
        assert!(candidates[0]
            .0
            .ends_with("Google Chrome.app/Contents/MacOS/Google Chrome"));
        assert_eq!(candidates[1].1, "com.microsoft.edgemac");
        assert_eq!(candidates[1].2, "UBF8T346G9");
        assert!(candidates[1]
            .0
            .ends_with("Microsoft Edge.app/Contents/MacOS/Microsoft Edge"));
        assert_eq!(candidates[2].1, "com.brave.Browser");
        assert_eq!(candidates[2].2, "KL8N8XSYF4");
        assert!(candidates[2]
            .0
            .ends_with("Brave Browser.app/Contents/MacOS/Brave Browser"));
        assert!(candidates
            .iter()
            .all(|(candidate, _, _)| candidate.is_absolute()));
    }

    #[test]
    fn codesign_identity_requires_exact_identifier_and_team() {
        let details = "Identifier=com.google.Chrome\nTeamIdentifier=EQHXZ8M8AV\n";
        assert!(codesign_identity_matches(
            details,
            "com.google.Chrome",
            "EQHXZ8M8AV"
        ));
        assert!(!codesign_identity_matches(
            details,
            "com.google.Chrome",
            "ATTACKER00"
        ));
        assert!(!codesign_identity_matches(
            "Identifier=com.google.Chrome\nTeamIdentifier=\n",
            "com.google.Chrome",
            "EQHXZ8M8AV"
        ));
    }

    #[test]
    fn vendor_verification_does_not_require_filesystem_metadata_hygiene() {
        let requirement = "=anchor apple generic and identifier \"com.example.Browser\"";
        assert_eq!(
            codesign_verification_args(requirement),
            [
                "--verify",
                "--strict=symlinks",
                "--test-requirement",
                requirement
            ]
        );
        assert!(!codesign_verification_args(requirement).contains(&"--strict"));
    }

    fn window(window_id: u32, pid: i32, title: &str) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id,
            pid,
            app_name: "Electron".to_owned(),
            title: title.to_owned(),
            bounds: crate::windows::WindowBounds {
                x: 120.0,
                y: 120.0,
                width: 940.0,
                height: 780.0,
            },
            layer: 0,
            z_index: Some(0),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: Some(true),
            space_ids: None,
        }
    }

    #[tokio::test]
    async fn browser_visual_feedback_updates_the_declared_session_cursor() {
        let registry = Arc::new(crate::cursor::CursorRegistry::new());
        let platform = MacOsBrowserPlatform::new(registry.clone());
        platform
            .visualize_browser_action(BrowserVisualAction {
                session: "browser-cursor-test".to_owned(),
                window_id: 77,
                cdp_target_id: "tab-A".to_owned(),
                tab_is_active: true,
                screen_x: Some(321.0),
                screen_y: Some(456.0),
                kind: BrowserVisualActionKind::Click,
            })
            .await;

        let state = registry
            .get("browser-cursor-test")
            .expect("browser action should materialize its session cursor");
        let position = state.position.expect("browser cursor position");
        assert_eq!((position.x, position.y), (321.0, 456.0));
    }

    #[tokio::test]
    async fn inactive_tab_feedback_materializes_but_does_not_move_its_cursor() {
        let registry = Arc::new(crate::cursor::CursorRegistry::new());
        let platform = MacOsBrowserPlatform::new(registry.clone());
        platform
            .visualize_browser_action(BrowserVisualAction {
                session: "browser-cursor-hidden".to_owned(),
                window_id: 77,
                cdp_target_id: "tab-hidden".to_owned(),
                tab_is_active: false,
                screen_x: Some(321.0),
                screen_y: Some(456.0),
                kind: BrowserVisualActionKind::Click,
            })
            .await;

        let state = registry
            .get("browser-cursor-hidden")
            .expect("browser action should establish its session-to-tab binding");
        assert!(
            state.position.is_none(),
            "an inactive tab must not animate or move its visible cursor"
        );
    }

    #[test]
    fn existing_profile_attach_declares_its_foreground_limitation() {
        let platform = MacOsBrowserPlatform::default();
        let limitation = platform
            .existing_profile_attach_background_limitation()
            .expect("macOS Chrome attachment brings Chrome forward");
        assert!(limitation.contains("Allow remote debugging?"));
    }

    #[test]
    fn guarded_background_attach_needs_a_window_chrome_will_not_bring_back() {
        let view = |on_current_space, is_on_screen| {
            Some(crate::windows::WindowSpaceView {
                on_current_space,
                is_on_screen,
            })
        };
        assert!(guarded_attach_allowed(view(Some(false), false)));
        assert!(guarded_attach_allowed(view(Some(true), true)));
        assert!(!guarded_attach_allowed(view(Some(true), false)));
        assert!(!guarded_attach_allowed(view(None, true)));
        assert!(!guarded_attach_allowed(None));
    }

    #[test]
    fn guarded_attach_flag_follows_live_guards() {
        assert!(!guarded_attach_active());
        let guard = SelfActivationGuard::start(i32::MAX);
        assert!(guarded_attach_active());
        drop(guard);
        assert!(!guarded_attach_active());
    }

    #[test]
    fn front_restore_never_targets_the_browser_or_an_invalid_pid() {
        assert!(!restore_front_app_if_browser_front(42, 42));
        assert!(!restore_front_app_if_browser_front(i64::MAX, 42));
        assert!(!restore_front_app_if_browser_front(42, i64::MIN));
    }

    #[test]
    fn devtools_active_port_read_refusal_names_the_macos_profile_protection() {
        let protected =
            devtools_active_port_read_refusal(&std::io::Error::from_raw_os_error(libc::EPERM));
        assert_eq!(protected.code, BrowserRefusalCode::BrowserRouteUnavailable);
        assert!(protected
            .message
            .starts_with("could not read the browser's DevToolsActivePort file: "));
        assert!(
            protected.message.contains("Full Disk Access"),
            "{}",
            protected.message
        );
        let detail = protected.detail.expect("an EPERM denial carries detail");
        assert_eq!(detail["resource"], "browser_profile");
        assert_eq!(detail["os_error"], libc::EPERM);
        assert_eq!(detail["hint"], PROFILE_PROTECTION_HINT);

        let mode_bits =
            devtools_active_port_read_refusal(&std::io::Error::from_raw_os_error(libc::EACCES));
        assert_eq!(mode_bits.code, BrowserRefusalCode::BrowserRouteUnavailable);
        assert!(!mode_bits.message.contains("Full Disk Access"));
        assert!(mode_bits.detail.is_none());
    }

    #[test]
    fn lsof_parser_accepts_only_loopback_listeners() {
        let input = "n127.0.0.1:9222\nn*:9333\nn[::1]:9444\nn0.0.0.0:9555\n";
        assert_eq!(parse_loopback_lsof_ports(input), vec![9222, 9444]);
    }

    async fn assert_owned_discovery_profile_case(case: &str) {
        use std::ffi::CString;
        use std::os::fd::AsRawFd;
        use std::sync::atomic::{AtomicUsize, Ordering};

        unsafe extern "C" {
            // In <spawn.h> since macOS 10.7; the libc crate does not bind it.
            fn posix_spawn_file_actions_addinherit_np(
                actions: *mut libc::posix_spawn_file_actions_t,
                fd: libc::c_int,
            ) -> libc::c_int;
        }
        struct ChildGuard(libc::pid_t);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                    libc::waitpid(self.0, std::ptr::null_mut(), 0);
                }
            }
        }
        let mut listeners = (0..3)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .collect::<Vec<_>>();
        listeners.sort_by_key(|listener| listener.local_addr().unwrap().port());
        let ports = listeners
            .iter()
            .map(|listener| listener.local_addr().unwrap().port())
            .collect::<Vec<_>>();
        let urls = ports
            .iter()
            .enumerate()
            .map(|(index, port)| format!("ws://127.0.0.1:{port}/devtools/browser/endpoint-{index}"))
            .collect::<Vec<_>>();
        let profile = tempfile::tempdir().unwrap();
        let active_port = profile.path().join("DevToolsActivePort");
        std::fs::write(
            &active_port,
            format!("{}\n/devtools/browser/endpoint-1\n", ports[1]),
        )
        .unwrap();
        let unrelated = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        match case {
            "missing_file" | "non_loopback" | "wrong_port" | "multiple" | "one_valid"
            | "no_valid" => std::fs::remove_file(&active_port).unwrap(),
            "malformed" => std::fs::write(&active_port, "not-a-port\n").unwrap(),
            "unreadable" => {
                std::fs::remove_file(&active_port).unwrap();
                std::fs::create_dir(&active_port).unwrap();
            }
            "uncorroborated" => std::fs::write(
                &active_port,
                format!(
                    "{}\n/devtools/browser/foreign\n",
                    unrelated.local_addr().unwrap().port()
                ),
            )
            .unwrap(),
            _ => {}
        }
        let mut args = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "read -r line".to_owned(),
            "endpoint-fixture".to_owned(),
        ];
        match case {
            "relative" => args.push("--user-data-dir=relative-profile".to_owned()),
            "absent_profile" => {}
            "conflicting" => args.extend([
                "--user-data-dir=/tmp/one".to_owned(),
                "--user-data-dir=/tmp/two".to_owned(),
            ]),
            _ => args.push(format!("--user-data-dir={}", profile.path().display())),
        }
        let args = args
            .into_iter()
            .map(|arg| CString::new(arg).unwrap())
            .collect::<Vec<_>>();
        let mut argv = args
            .iter()
            .map(|arg| arg.as_ptr().cast_mut())
            .collect::<Vec<_>>();
        argv.push(std::ptr::null_mut());
        // `read` blocks until the guard kills the child: the test holds the writer.
        let (stdin, _stdin_writer) = std::io::pipe().unwrap();
        // The child must own exactly the named listeners. CLOEXEC_DEFAULT keeps
        // a socket a parallel test has not yet marked CLOEXEC out of the child,
        // and posix_spawn avoids fork, whose child-side atfork handlers can crash
        // while another test thread is inside libnotify.
        let pid = unsafe {
            let mut actions = std::ptr::null_mut();
            let mut attributes = std::ptr::null_mut();
            assert_eq!(libc::posix_spawn_file_actions_init(&mut actions), 0);
            assert_eq!(libc::posix_spawnattr_init(&mut attributes), 0);
            assert_eq!(
                libc::posix_spawnattr_setflags(
                    &mut attributes,
                    libc::POSIX_SPAWN_CLOEXEC_DEFAULT as libc::c_short
                ),
                0
            );
            for fd in [1, 2] {
                assert_eq!(
                    libc::posix_spawn_file_actions_addopen(
                        &mut actions,
                        fd,
                        c"/dev/null".as_ptr(),
                        libc::O_WRONLY,
                        0
                    ),
                    0
                );
            }
            assert_eq!(
                libc::posix_spawn_file_actions_adddup2(&mut actions, stdin.as_raw_fd(), 0),
                0
            );
            for fd in listeners.iter().map(AsRawFd::as_raw_fd) {
                assert_eq!(posix_spawn_file_actions_addinherit_np(&mut actions, fd), 0);
            }
            let mut pid = 0;
            let spawned = libc::posix_spawn(
                &mut pid,
                args[0].as_ptr(),
                &actions,
                &attributes,
                argv.as_ptr(),
                *libc::_NSGetEnviron(),
            );
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attributes);
            assert_eq!(spawned, 0, "posix_spawn fixture");
            pid
        };
        let _child = ChildGuard(pid);
        let pid = i64::from(pid);
        assert_eq!(loopback_ports_for_pid(pid).await.unwrap(), ports);
        let counts = Arc::new([
            AtomicUsize::new(0),
            AtomicUsize::new(0),
            AtomicUsize::new(0),
        ]);
        let mut servers = Vec::new();
        for (index, listener) in listeners.into_iter().enumerate() {
            listener.set_nonblocking(true).unwrap();
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let url = match case {
                "non_loopback" => format!(
                    "ws://example.invalid:{}/devtools/browser/foreign",
                    ports[index]
                ),
                "wrong_port" => urls[(index + 1) % 3].clone(),
                "one_valid" if index == 0 => urls[1].clone(),
                "one_valid" if index == 2 => {
                    "ws://example.invalid:1/devtools/browser/foreign".into()
                }
                _ => urls[index].clone(),
            };
            let body = if case == "no_valid" {
                "{}".to_owned()
            } else {
                serde_json::json!({"webSocketDebuggerUrl": url}).to_string()
            };
            let counts = counts.clone();
            servers.push(tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut request = [0; 4096];
                    let _ = stream.read(&mut request).await;
                    counts[index].fetch_add(1, Ordering::SeqCst);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                }
            }));
        }
        let take_counts =
            || std::array::from_fn::<_, 3, _>(|index| counts[index].swap(0, Ordering::SeqCst));
        let platform = MacOsBrowserPlatform::new(Arc::new(crate::cursor::CursorRegistry::new()));
        let endpoint = platform.discover_owned_endpoint(pid).await;
        let expected_counts = match case {
            "absolute" | "conflicting" | "malformed" | "unreadable" => [0, 0, 0],
            "non_loopback" | "wrong_port" | "no_valid" => [1, 1, 1],
            "one_valid" => [1, 1, 0],
            _ => [1, 0, 0],
        };
        assert_eq!(take_counts(), expected_counts, "owned probes: {case}");
        match case {
            "conflicting" | "malformed" | "unreadable" => {
                let code = match case {
                    "conflicting" => BrowserRefusalCode::BrowserBindingAmbiguous,
                    "malformed" => BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                    _ => BrowserRefusalCode::BrowserRouteUnavailable,
                };
                assert_eq!(endpoint.unwrap_err().code, code);
                assert_eq!(
                    platform
                        .discover_existing_profile_endpoint(pid)
                        .await
                        .unwrap_err()
                        .code,
                    code
                );
                assert_eq!(take_counts(), [0, 0, 0]);
            }
            "non_loopback" | "wrong_port" | "no_valid" => {
                assert!(endpoint.unwrap().is_none());
                assert!(platform
                    .discover_existing_profile_endpoint(pid)
                    .await
                    .unwrap()
                    .is_none());
                assert_eq!(take_counts(), [1, 1, 1]);
            }
            _ => {
                let endpoint = endpoint.unwrap().unwrap();
                let index = usize::from(matches!(case, "absolute" | "one_valid"));
                assert_eq!(endpoint.ws_url, urls[index]);
                assert_eq!(endpoint.ownership.owner_pid, pid);
                assert_eq!(
                    endpoint.transport,
                    if case == "absolute" {
                        EndpointTransport::DevToolsActivePort
                    } else {
                        EndpointTransport::LegacyJsonVersion
                    }
                );
                if case != "absolute" {
                    assert_eq!(
                        endpoint.ownership.detail.as_deref(),
                        Some("lsof loopback listener owner plus /json/version")
                    );
                }
            }
        }
        match case {
            "absolute" => {
                assert_eq!(
                    platform
                        .discover_existing_profile_endpoint(pid)
                        .await
                        .unwrap()
                        .unwrap()
                        .ws_url,
                    urls[1]
                );
                assert_eq!(
                    platform
                        .discover_spawned_endpoint(pid, &urls[1])
                        .await
                        .unwrap()
                        .unwrap()
                        .ws_url,
                    urls[1]
                );
                assert!(platform
                    .discover_spawned_endpoint(pid, &urls[0])
                    .await
                    .unwrap()
                    .is_none());
                assert_eq!(
                    platform
                        .reprove_existing_profile_endpoint(pid, &urls[0])
                        .await
                        .unwrap_err()
                        .code,
                    BrowserRefusalCode::BrowserEndpointOwnerMismatch
                );
                assert_eq!(take_counts(), [0, 0, 0]);
            }
            "relative" => {
                assert_eq!(
                    platform
                        .discover_existing_profile_endpoint(pid)
                        .await
                        .unwrap_err()
                        .code,
                    BrowserRefusalCode::BrowserRouteUnavailable
                );
                assert_eq!(
                    platform
                        .reprove_existing_profile_endpoint(pid, &urls[0])
                        .await
                        .unwrap_err()
                        .code,
                    BrowserRefusalCode::BrowserRouteUnavailable
                );
                assert_eq!(take_counts(), [0, 0, 0]);
            }
            "multiple" => {
                assert_eq!(
                    platform
                        .discover_existing_profile_endpoint(pid)
                        .await
                        .unwrap_err()
                        .code,
                    BrowserRefusalCode::BrowserBindingAmbiguous
                );
                assert_eq!(take_counts(), [1, 1, 0]);
                assert_eq!(
                    platform
                        .reprove_existing_profile_endpoint(pid, &urls[0])
                        .await
                        .unwrap()
                        .unwrap()
                        .ws_url,
                    urls[0]
                );
                assert_eq!(take_counts(), [0, 0, 0]);
            }
            "one_valid" => {
                assert_eq!(
                    platform
                        .discover_existing_profile_endpoint(pid)
                        .await
                        .unwrap()
                        .unwrap()
                        .ws_url,
                    urls[1]
                );
                assert_eq!(take_counts(), [1, 1, 1]);
            }
            _ => {}
        }
        for server in servers {
            server.abort();
        }
    }

    #[tokio::test]
    async fn owned_discovery_prefers_profile_endpoint_over_inherited_listener() {
        assert_owned_discovery_profile_case("absolute").await;
    }

    #[tokio::test]
    async fn owned_discovery_relative_profile_keeps_listener_fallback_and_consent_strict() {
        assert_owned_discovery_profile_case("relative").await;
    }

    #[tokio::test]
    async fn owned_discovery_missing_profile_or_file_keeps_listener_fallback() {
        assert_owned_discovery_profile_case("absent_profile").await;
        assert_owned_discovery_profile_case("missing_file").await;
        assert_owned_discovery_profile_case("uncorroborated").await;
    }

    #[tokio::test]
    async fn owned_discovery_rejects_conflicting_profiles_and_malformed_port_file() {
        assert_owned_discovery_profile_case("conflicting").await;
        assert_owned_discovery_profile_case("malformed").await;
        assert_owned_discovery_profile_case("unreadable").await;
    }

    #[tokio::test]
    async fn owned_discovery_rejects_non_loopback_fallback() {
        assert_owned_discovery_profile_case("non_loopback").await;
        assert_owned_discovery_profile_case("wrong_port").await;
    }

    #[tokio::test]
    async fn existing_discovery_requires_one_endpoint_but_reproof_keeps_exact_approval() {
        for case in ["multiple", "one_valid", "no_valid"] {
            assert_owned_discovery_profile_case(case).await;
        }
    }

    #[test]
    fn helium_identity_and_default_profile_are_product_specific() {
        assert!(is_chromium("Helium", "net.imput.helium"));
        assert_eq!(
            browser_product("Helium", "net.imput.helium"),
            BrowserProduct::Helium
        );
        assert_eq!(
            browser_product("Helium Helper", "net.imput.helium.helper"),
            BrowserProduct::Helium
        );
        assert_eq!(
            browser_product("HeliumNotes", "net.example.heliumnotes"),
            BrowserProduct::Other
        );
        assert!(!is_chromium("HeliumNotes", "net.example.heliumnotes"));
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        assert_eq!(
            default_user_data_dir(BrowserProduct::Helium),
            Some(home.join("Library/Application Support/net.imput.helium"))
        );
    }

    #[test]
    fn browser_classifier_covers_embedded_and_standalone_chromium() {
        assert!(is_chromium("Electron", "com.example.fixture"));
        assert!(is_chromium("Google Chrome", "com.google.Chrome"));
        assert!(!is_chromium("Safari", "com.apple.Safari"));
        assert!(!is_chromium("Search", "com.example.Search"));
        assert!(!is_chromium("Operator", "com.example.Operator"));
    }

    #[test]
    fn user_data_dir_parser_preserves_exact_custom_argv_path() {
        let custom = std::env::temp_dir().join("cua browser profile with spaces");
        let arg = format!("--user-data-dir={}", custom.display()).into_bytes();
        assert_eq!(
            user_data_dir_from_arguments_with_relative_fallback(
                &[b"/Applications/Chrome".to_vec(), arg],
                None,
                false
            )
            .expect("one absolute custom profile"),
            Some(custom)
        );
    }

    #[test]
    fn user_data_dir_parser_does_not_treat_a_path_as_authority() {
        let default = PathBuf::from("/tmp/default-browser-data");
        assert_eq!(
            user_data_dir_from_arguments_with_relative_fallback(
                &[b"/Applications/Chrome".to_vec()],
                Some(default.clone()),
                false
            )
            .expect("default path"),
            Some(default)
        );
        assert!(user_data_dir_from_arguments_with_relative_fallback(
            &[
                b"/Applications/Chrome".to_vec(),
                b"--user-data-dir=/tmp/one".to_vec(),
                b"--user-data-dir=/tmp/two".to_vec(),
            ],
            None,
            false,
        )
        .is_err());
    }

    #[test]
    fn embedded_window_proof_ignores_untitled_window_server_helpers() {
        let mut helper = window(8, 42, "");
        helper.is_on_screen = false;
        let ids = exact_browser_surface_ids([window(7, 42, "CuaTestHarness Electron"), helper], 42);
        assert_eq!(ids, vec![7]);
    }

    #[test]
    fn embedded_window_proof_retains_multiple_titled_browser_surfaces() {
        let ids = exact_browser_surface_ids(
            [
                window(7, 42, "Primary browser window"),
                window(8, 42, "Secondary browser window"),
            ],
            42,
        );
        assert_eq!(ids, vec![7, 8]);
    }

    #[test]
    fn guarded_isolated_child_stops_the_launch_guard_once_the_child_exits() {
        use std::sync::atomic::Ordering;
        let state = Arc::new(IsolatedLaunchGuardState::default());
        let mut child = GuardedIsolatedBrowserChild {
            child: std::process::Command::new("/usr/bin/true")
                .spawn()
                .expect("spawn /usr/bin/true"),
            state: Arc::clone(&state),
            prior_front: None,
            watch: None,
        };
        assert!(!state.stop.load(Ordering::SeqCst));
        assert!(child.wait().expect("wait on /usr/bin/true").success());
        assert!(state.stop.load(Ordering::SeqCst));
    }

    #[test]
    fn isolated_launch_foreground_report_distinguishes_restore_deadline_and_stand_down() {
        use std::sync::atomic::Ordering;
        let clean = IsolatedLaunchGuardState::default();
        assert_eq!(
            isolated_launch_foreground_report(&clean, Some(99), true, || panic!("no poll needed")),
            IsolatedLaunchForeground {
                came_forward: false,
                restored_frontmost: false,
                may_restore: true,
            }
        );

        let reverted = IsolatedLaunchGuardState::default();
        reverted.came_forward.store(true, Ordering::SeqCst);
        reverted.restored.store(true, Ordering::SeqCst);
        assert_eq!(
            isolated_launch_foreground_report(&reverted, Some(99), true, || Some(500)),
            IsolatedLaunchForeground {
                came_forward: true,
                restored_frontmost: true,
                may_restore: true,
            }
        );

        let pending_confirm = IsolatedLaunchGuardState::default();
        pending_confirm.came_forward.store(true, Ordering::SeqCst);
        pending_confirm
            .attempted_restore
            .store(true, Ordering::SeqCst);
        assert!(
            isolated_launch_foreground_report(&pending_confirm, Some(99), true, || Some(99))
                .restored_frontmost
        );
        assert!(
            !isolated_launch_foreground_report(&pending_confirm, Some(99), true, || Some(500))
                .restored_frontmost
        );

        // Deadline expiry disarms the watch, yet still allows core to restore if
        // the browser finishes a slow cold launch in the foreground.
        let expired = IsolatedLaunchGuardState::default();
        expired.deadline_reached.store(true, Ordering::SeqCst);
        assert!(
            isolated_launch_foreground_report(&expired, Some(99), false, || Some(500)).may_restore
        );

        // Standing down after a user or driver focus switch disables core restore.
        let stood_down = IsolatedLaunchGuardState::default();
        stood_down.stood_down.store(true, Ordering::SeqCst);
        stood_down.came_forward.store(true, Ordering::SeqCst);
        assert_eq!(
            isolated_launch_foreground_report(&stood_down, Some(99), false, || Some(99)),
            IsolatedLaunchForeground {
                came_forward: true,
                restored_frontmost: false,
                may_restore: false,
            }
        );

        // Watch disarmed without deadline expiry (user clicked Chrome mid-launch).
        let watch_left = IsolatedLaunchGuardState::default();
        assert!(
            !isolated_launch_foreground_report(&watch_left, Some(99), false, || Some(500))
                .may_restore
        );
    }
}
