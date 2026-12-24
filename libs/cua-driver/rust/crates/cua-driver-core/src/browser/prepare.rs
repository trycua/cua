// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Acting `browser_prepare` implementation for driver-owned Chromium profiles.

use crate::desktop_state::DesktopMode;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::engine::unsupported_engine_refusal;
use super::platform::{
    BrowserConsentAction, BrowserConsentOutcome, BrowserConsentRequest,
    ExistingProfileSetupOutcome, ExistingProfileSetupRequest, IsolatedBrowserProcess,
    IsolatedLaunchForeground, PrepareAction, PrepareAttachment, PrepareAttachmentKind,
    PrepareOutcome, PrepareProfile, PrepareProfileMode, PrepareRequest, PrepareSideEffects,
    PrepareStrategy,
};
use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use super::types::{
    BrowserEngineFamily, BrowserProduct, EndpointOwnershipMethod, EndpointOwnershipProof,
    OwnedEndpoint,
};
use super::BrowserEngine;

const PROFILE_MARKER: &str = ".cua-driver-owned-profile.json";
const PROFILE_SCHEMA: &str = "cua-driver-browser-profile-v1";

/// Own only the preparing grant's socket hold until the probe succeeds.
/// Cancellation may happen while awaiting CDP or the optional consent handler.
struct PendingSocketProbe {
    pool: super::cdp_ws::CdpPool,
    ws_url: String,
    generation: Option<u64>,
}

impl PendingSocketProbe {
    async fn release(&mut self) {
        if let Some(generation) = self.generation {
            self.pool.release_existing(&self.ws_url, generation).await;
            self.generation = None;
        }
    }
}

impl Drop for PendingSocketProbe {
    fn drop(&mut self) {
        let Some(generation) = self.generation.take() else {
            return;
        };
        let pool = self.pool.shared_handle();
        let ws_url = self.ws_url.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                pool.release_existing(&ws_url, generation).await;
            });
        }
    }
}

async fn claim_responsive_existing_profile_socket(
    pool: &super::cdp_ws::CdpPool,
    ws_url: &str,
    generation: u64,
) -> anyhow::Result<Arc<super::cdp_ws::CdpConnection>> {
    let connection = pool.claim_existing(ws_url, generation).await?;
    let mut pending = PendingSocketProbe {
        pool: pool.shared_handle(),
        ws_url: ws_url.to_owned(),
        generation: Some(generation),
    };
    if let Err(error) = connection
        .call(None, "Target.getTargets", serde_json::json!({}))
        .await
    {
        // A completed WebSocket handshake alone does not prove the browser
        // can answer CDP. Release this grant's hold so a later claim can
        // redial when it was the last holder; preserve any peer's socket.
        pending.release().await;
        return Err(anyhow::anyhow!(
            "the approved browser socket did not answer its liveness probe: {error}"
        ));
    }
    pending.generation = None;
    Ok(connection)
}

fn validate_profile(profile: &PrepareProfile) -> Result<(), BrowserRefusal> {
    match profile.mode {
        PrepareProfileMode::IsolatedNew => {
            if profile.name.is_some() {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "profile.name is not valid with mode=isolated_new",
                ));
            }
        }
        PrepareProfileMode::IsolatedNamed => {
            let Some(name) = profile.name.as_deref() else {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "profile.name is required with mode=isolated_named",
                ));
            };
            if name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "profile.name must be 1-64 ASCII letters, digits, '-' or '_'",
                ));
            }
        }
    }
    Ok(())
}

/// How long the driver itself looks for the exact browser-owned prompt and
/// presses its Allow action.
const AUTOMATIC_CONSENT_BOUND: Duration = Duration::from_secs(4);

/// How long an attach the person can see keeps the browser's pending
/// connection open for them to answer a prompt the driver did not answer.
/// Chrome ties each approval to the one connection that raised the prompt:
/// closing that connection early leaves a prompt whose Allow attaches
/// nothing, and the next attempt raises another one.
pub(crate) const PERSON_CONSENT_BOUND: Duration = Duration::from_secs(120);

/// Refusal for a prompt nobody answered before the attempt gave up.
fn unanswered_consent_refusal(waited: Duration, cause: Option<BrowserRefusal>) -> BrowserRefusal {
    BrowserRefusal::new(
        BrowserRefusalCode::BrowserConsentRequired,
        format!(
            "the browser's \"Allow remote debugging?\" prompt was not answered within {} s; the \
             driver closed its pending connection and the prompt, and changed nothing else",
            waited.as_secs().max(AUTOMATIC_CONSENT_BOUND.as_secs())
        ),
    )
    .with_detail(serde_json::json!({
        "reason": "browser_consent_unanswered",
        "waited_for_person_ms": waited.as_millis() as u64,
        "driver_cause": cause,
    }))
}

/// Refusal for a pending connection the browser closed without approving it.
fn declined_consent_refusal(
    error: &anyhow::Error,
    cause: Option<BrowserRefusal>,
) -> BrowserRefusal {
    BrowserRefusal::new(
        BrowserRefusalCode::BrowserConsentRevoked,
        "the browser closed the pending DevTools connection without approving it, so the \
         remote-debugging prompt was cancelled or dismissed",
    )
    .with_detail(serde_json::json!({
        "reason": "browser_consent_declined",
        "connection_error": error.to_string(),
        "driver_cause": cause,
    }))
}

/// Keep the one pending connection open while a person answers the prompt.
/// The browser completes the connection only after Allow, so the claim result
/// is the ground truth: success means the person approved this exact
/// connection; a closed connection means they declined it.
async fn await_person_consent<T, Claim>(
    claim: &mut Pin<Box<Claim>>,
    person_wait: Duration,
    cause: Option<BrowserRefusal>,
) -> Result<(anyhow::Result<T>, bool), BrowserRefusal>
where
    Claim: Future<Output = anyhow::Result<T>>,
{
    if person_wait.is_zero() {
        // Nobody can see the prompt: report what the observation found.
        return Err(match cause {
            Some(cause) => cause,
            None => unanswered_consent_refusal(person_wait, None),
        });
    }
    match tokio::time::timeout(person_wait, claim.as_mut()).await {
        Ok(Ok(value)) => Ok((Ok(value), true)),
        Ok(Err(error)) => Err(declined_consent_refusal(&error, cause)),
        Err(_) => Err(unanswered_consent_refusal(person_wait, cause)),
    }
}

async fn claim_with_optional_consent<T, Claim, Consent>(
    claim: &mut Pin<Box<Claim>>,
    action: &BrowserConsentAction,
    consent: Consent,
    person_wait: Duration,
) -> Result<(anyhow::Result<T>, bool), BrowserRefusal>
where
    Claim: Future<Output = anyhow::Result<T>>,
    Consent: Future<Output = Result<BrowserConsentOutcome, BrowserRefusal>>,
{
    // A timeout may stop observation, but must not detach a committed native worker.
    let mut consent = Box::pin(consent);
    let (result, outcome) = {
        let mut bounded = Box::pin(tokio::time::timeout(
            AUTOMATIC_CONSENT_BOUND,
            consent.as_mut(),
        ));
        tokio::select! {
            result = claim.as_mut() => {
                if !action.started() {
                    return Ok((result, false));
                }
                (Some(result), bounded.await)
            },
            outcome = bounded.as_mut() => (None, outcome),
        }
    };
    if !action.started() {
        // The driver did not act on the prompt. Whatever the observation
        // reported (no exact prompt found, an ambiguous or unreadable one, or
        // its own deadline), the browser's pending connection still decides
        // the outcome. Stop observing, but keep that connection open for the
        // person instead of dropping it and orphaning the prompt.
        match outcome {
            Ok(Ok(BrowserConsentOutcome::Accepted)) => {
                return Ok((claim.as_mut().await, true));
            }
            Ok(Ok(BrowserConsentOutcome::NotPresent)) => {
                return Ok((claim.as_mut().await, false));
            }
            // The platform has no route to observe this browser's prompt at
            // all; nothing here can be answered on its behalf.
            Ok(Err(cause)) if cause.code == BrowserRefusalCode::BrowserRouteUnavailable => {
                return Err(cause);
            }
            Ok(Err(cause)) => {
                drop(consent);
                return await_person_consent(claim, person_wait, Some(cause)).await;
            }
            Err(_) => {
                drop(consent);
                return await_person_consent(claim, person_wait, None).await;
            }
        }
    }
    let consent_timed_out = outcome.is_err();
    let outcome = match outcome {
        Ok(outcome) => outcome?,
        Err(_) => consent.await.map_err(|mut error| {
            error
                .message
                .push_str(" (consent attempt deadline expired)");
            error
        })?,
    };
    if outcome != BrowserConsentOutcome::Accepted {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "browser consent action did not produce a confirmed outcome",
        ));
    }
    let result = match result {
        Some(result) => result,
        None if !consent_timed_out => claim.as_mut().await,
        None => tokio::time::timeout(AUTOMATIC_CONSENT_BOUND, claim.as_mut())
            .await
            .map_err(|_| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "browser reconnect did not settle after confirmed consent",
                )
            })?,
    };
    Ok((result, true))
}

/// Pause between observation attempts that fail at once (an unreadable or
/// ambiguous prompt), so the loop never spins.
const CONSENT_REOBSERVE_PACE: Duration = Duration::from_millis(250);

/// Hold the browser's pending connection and answer its prompt.
///
/// The browser completes the connection only after its "Allow remote
/// debugging?" prompt is answered, and the prompt can render well after the
/// connection is raised: on a loaded machine, or before the browser has built
/// the accessibility tree the driver reads it from. One observation lasts
/// `AUTOMATIC_CONSENT_BOUND`. When it ends without finding the exact prompt,
/// the driver observes again for as long as a person could still answer
/// (`person_wait`), instead of leaving a prompt that appears late unanswered
/// until that bound runs out. Each observation presses only the exact Allow
/// action for the approved pid and window, like the first. Observation that
/// has already acted, or that proves the platform cannot read the prompt,
/// ends the attempt at once. `person_wait` of zero keeps a single observation.
async fn claim_with_delayed_consent<T, Claim, Consent, MakeConsent>(
    claim: Claim,
    mut consent: MakeConsent,
    person_wait: Duration,
) -> Result<(anyhow::Result<T>, bool), BrowserRefusal>
where
    MakeConsent: FnMut(BrowserConsentAction) -> Consent,
    Claim: Future<Output = anyhow::Result<T>>,
    Consent: Future<Output = Result<BrowserConsentOutcome, BrowserRefusal>>,
{
    let mut claim = Box::pin(claim);
    let initial = tokio::select! {
        result = &mut claim => Some(result),
        _ = tokio::time::sleep(Duration::from_millis(500)) => None,
    };
    if let Some(result) = initial {
        return Ok((result, false));
    }
    let deadline = tokio::time::Instant::now() + person_wait;
    let mut last_cause: Option<BrowserRefusal> = None;
    let mut observed_without_prompt = false;
    loop {
        let action = BrowserConsentAction::default();
        let attempt_began = tokio::time::Instant::now();
        let error = match claim_with_optional_consent(
            &mut claim,
            &action,
            consent(action.clone()),
            Duration::ZERO,
        )
        .await
        {
            Ok((result, accepted)) => {
                return if observed_without_prompt && !accepted {
                    settled_by_person(result, last_cause)
                } else {
                    Ok((result, accepted))
                };
            }
            Err(error) => error,
        };
        if person_wait.is_zero()
            || action.started()
            || error.code == BrowserRefusalCode::BrowserRouteUnavailable
        {
            return Err(error);
        }
        if error.code != BrowserRefusalCode::BrowserConsentRequired {
            last_cause = Some(error);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(unanswered_consent_refusal(person_wait, last_cause));
        }
        observed_without_prompt = true;
        if attempt_began.elapsed() < CONSENT_REOBSERVE_PACE {
            tokio::select! {
                result = claim.as_mut() => return settled_by_person(result, last_cause),
                _ = tokio::time::sleep(CONSENT_REOBSERVE_PACE) => {}
            }
        }
    }
}

/// The connection settled while the driver was not acting on a prompt: the
/// person answered it (success) or declined it (the browser closed it).
fn settled_by_person<T>(
    result: anyhow::Result<T>,
    cause: Option<BrowserRefusal>,
) -> Result<(anyhow::Result<T>, bool), BrowserRefusal> {
    match result {
        Ok(value) => Ok((Ok(value), true)),
        Err(error) => Err(declined_consent_refusal(&error, cause)),
    }
}

async fn retry_claim_after_accepted_consent<T, Retry>(
    initial: anyhow::Result<T>,
    accepted_consent: bool,
    retry: Retry,
) -> Result<(anyhow::Result<T>, Option<anyhow::Error>, bool), BrowserRefusal>
where
    Retry: Future<Output = Result<(anyhow::Result<T>, bool), BrowserRefusal>>,
{
    match initial {
        Ok(value) => Ok((Ok(value), None, false)),
        Err(initial_error) if accepted_consent => {
            let (result, displayed_consent_prompt) = retry.await?;
            Ok((result, Some(initial_error), displayed_consent_prompt))
        }
        Err(error) => Ok((Err(error), None, false)),
    }
}

/// Record the foreground effects of an existing-profile attachment on its
/// outcome, or on its refusal's detail: whether the browser came to the front
/// during the call, and whether the user's previous app was brought back
/// (`None` when no restore was attempted).
fn note_attach_foreground(
    result: &mut Result<PrepareOutcome, BrowserRefusal>,
    came_forward: bool,
    restored: Option<bool>,
) {
    match result {
        Ok(outcome) => {
            outcome.side_effects.foregrounded_window |= came_forward;
            if let Some(restored) = restored {
                outcome.side_effects.restored_frontmost_app = restored;
            }
        }
        Err(error) => {
            if let Some(serde_json::Value::Object(detail)) = error.detail.as_mut() {
                if came_forward {
                    detail.insert("foregrounded_window".to_owned(), true.into());
                }
                if let Some(restored) = restored {
                    detail.insert("restored_frontmost_app".to_owned(), restored.into());
                }
            }
        }
    }
}

/// Reconcile an isolated browser launch's foreground signals, restoring
/// `previous_front` when the launched browser (or its promoted launcher-handoff
/// pid) is still frontmost and the platform launch guard has not stood down.
///
/// Follows the same contract as existing-profile attachment:
/// - `foregrounded_window` is `true` whenever the browser came to the front
///   during the call, even if it was restored or another app later took focus.
/// - `restored_frontmost_app` is `true` only when the browser came forward and
///   the prior frontmost app was brought back (never while the browser remains
///   frontmost).
fn resolve_isolated_launch_foreground(
    previous_front: Option<i64>,
    current_front: Option<i64>,
    child_pid: i64,
    runtime_pid: Option<i64>,
    launch_fg: IsolatedLaunchForeground,
    watch_saw: bool,
    restore: impl FnOnce(i64, i64) -> bool,
) -> (bool, bool) {
    let browser_in_front =
        current_front.filter(|pid| *pid == child_pid || runtime_pid == Some(*pid));
    let came_forward = launch_fg.came_forward || watch_saw || browser_in_front.is_some();
    let Some(browser_pid) = browser_in_front else {
        return (came_forward, came_forward && launch_fg.restored_frontmost);
    };
    if !launch_fg.may_restore {
        return (came_forward, false);
    }
    let Some(previous) = previous_front.filter(|prev| *prev != browser_pid) else {
        return (came_forward, false);
    };
    (came_forward, restore(previous, browser_pid))
}

async fn finalize_isolated_launch_foreground(
    platform: &Arc<dyn super::platform::BrowserPlatform>,
    previous_front: Option<i64>,
    child_pid: i64,
    runtime_pid: Option<i64>,
    launch_fg: IsolatedLaunchForeground,
    watch_saw: bool,
) -> (bool, bool) {
    let current_front = platform.frontmost_app_pid();
    let mut pending_restore = None;
    let outcome = resolve_isolated_launch_foreground(
        previous_front,
        current_front,
        child_pid,
        runtime_pid,
        launch_fg,
        watch_saw,
        |previous, browser_pid| {
            pending_restore = Some((previous, browser_pid));
            false
        },
    );
    if let Some((previous, browser_pid)) = pending_restore {
        let platform = Arc::clone(platform);
        let restored = tokio::task::spawn_blocking(move || {
            platform.restore_frontmost_app(previous, browser_pid)
        })
        .await
        .unwrap_or(false);
        (outcome.0, restored)
    } else {
        outcome
    }
}

fn with_setup_side_effects(
    mut error: BrowserRefusal,
    setup: &ExistingProfileSetupOutcome,
) -> BrowserRefusal {
    if !setup.opened_setup_page
        && !setup.closed_setup_page
        && !setup.enabled_remote_debugging
        && !setup.used_bounded_pixel_fallback
        && !setup.focused_setup_address_field
        && !setup.foregrounded_window
        && !setup.injected_global_input
    {
        return error;
    }
    let cause = error.detail.take();
    error.detail = Some(serde_json::json!({
        "setup_side_effects": {
            "opened_setup_page": setup.opened_setup_page,
            "closed_setup_page": setup.closed_setup_page,
            "focused_setup_address_field": setup.focused_setup_address_field,
            "enabled_remote_debugging": setup.enabled_remote_debugging,
            "used_bounded_pixel_fallback": setup.used_bounded_pixel_fallback,
            "foregrounded_window": setup.foregrounded_window,
            "injected_global_input": setup.injected_global_input,
        },
        "cause": cause,
    }));
    error
}

fn with_prepare_side_effects(
    mut error: BrowserRefusal,
    setup: &ExistingProfileSetupOutcome,
    displayed_consent_prompt: bool,
) -> BrowserRefusal {
    error = with_setup_side_effects(error, setup);
    if !displayed_consent_prompt {
        return error;
    }
    let mut detail = match error.detail.take() {
        Some(serde_json::Value::Object(detail)) => detail,
        Some(cause) => {
            let mut detail = serde_json::Map::new();
            detail.insert("cause".to_owned(), cause);
            detail
        }
        None => serde_json::Map::new(),
    };
    detail.insert(
        "displayed_consent_prompt".to_owned(),
        serde_json::Value::Bool(true),
    );
    error.detail = Some(serde_json::Value::Object(detail));
    error
}

/// An existing-profile setup the platform holds open until core calls
/// `commit` or `rollback`. Drop rolls back only a request that was cancelled
/// mid-flight, and logs it.
struct PendingExistingProfileSetup {
    platform: Arc<dyn super::platform::BrowserPlatform>,
    request: ExistingProfileSetupRequest,
    // Set only once the platform call returns, so a cancellation while it is
    // awaited still reaches the Drop backstop.
    settled: bool,
}

impl PendingExistingProfileSetup {
    fn new(
        platform: Arc<dyn super::platform::BrowserPlatform>,
        request: ExistingProfileSetupRequest,
    ) -> Self {
        Self {
            platform,
            request,
            settled: false,
        }
    }

    async fn rollback(mut self, error: BrowserRefusal) -> BrowserRefusal {
        let result = self
            .platform
            .abort_existing_profile_setup(self.request.clone(), error)
            .await;
        self.settled = true;
        result
    }

    /// A failed commit is rolled back by the platform before it returns.
    async fn commit(mut self) -> Result<bool, BrowserRefusal> {
        let result = self
            .platform
            .commit_existing_profile_setup(self.request.clone())
            .await;
        self.settled = true;
        result
    }
}

async fn rollback_pending_setup(
    setup: Option<PendingExistingProfileSetup>,
    error: BrowserRefusal,
) -> BrowserRefusal {
    match setup {
        Some(setup) => setup.rollback(error).await,
        None => error,
    }
}

impl Drop for PendingExistingProfileSetup {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let request = self.request.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::error!(
                pid = request.pid,
                window_id = request.window_id,
                "existing-profile setup dropped outside a runtime; its pending setup was not rolled back"
            );
            return;
        };
        tracing::warn!(
            pid = request.pid,
            window_id = request.window_id,
            "existing-profile setup dropped before commit or rollback; scheduling rollback"
        );
        let platform = self.platform.clone();
        let error = BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingStale,
            "the existing-profile setup request ended before commit; rolling back its exact pending setup",
        );
        runtime.spawn(async move {
            let _ = platform.abort_existing_profile_setup(request, error).await;
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ProfileMarker {
    schema: String,
    mode: PrepareProfileMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

struct PreparedProfile {
    path: PathBuf,
    created: bool,
    delete_on_cleanup: bool,
    marker: ProfileMarker,
}

#[cfg(unix)]
const ISOLATED_BROWSER_SIGTERM_GRACE: Duration = Duration::from_millis(200);
#[cfg(unix)]
const ISOLATED_BROWSER_EXIT_POLL: Duration = Duration::from_millis(10);

/// Signal the process group led by `pid` only when `pid` is a valid group
/// leader (`2..=i32::MAX`) and is still an unreaped direct child of this
/// process (checked via `waitid(P_PID, ..., WEXITED | WNOWAIT | WNOHANG)`).
/// Refusing `pid <= 1`, overflow, and already-reaped leaders prevents calling
/// `kill(0, ...)`, `kill(-1, ...)`, or signalling a recycled PGID.
///
/// Returns `true` when at least one group signal was issued.
#[cfg(unix)]
fn terminate_process_group(pid: u32, grace: Duration) -> bool {
    let Some(group) = crate::process::process_group_target(pid) else {
        return false;
    };
    let Ok(exited) = crate::process::leader_exited(pid, false) else {
        return false;
    };
    if exited || grace.is_zero() {
        // SAFETY: `process_group_target` never yields 0 or -1, and
        // `leader_exited` just confirmed `pid` is still an unreaped child
        // pinning its PGID.
        unsafe {
            libc::kill(group, libc::SIGKILL);
        }
        return true;
    }
    // SAFETY: `process_group_target` never yields 0 or -1, and
    // `leader_exited` just confirmed `pid` is still an unreaped child
    // pinning its PGID.
    if unsafe { libc::kill(group, libc::SIGTERM) } != 0 {
        return false;
    }
    let deadline = Instant::now() + grace;
    loop {
        match crate::process::leader_exited(pid, false) {
            Ok(true) => break,
            // Already reaped elsewhere; never signal a potentially reused PGID.
            Err(_) => return true,
            Ok(false) => {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                std::thread::sleep(ISOLATED_BROWSER_EXIT_POLL.min(deadline - now));
            }
        }
    }
    // Sweep any remaining descendants (or a leader that ignored SIGTERM) while
    // the unreaped leader still holds its PGID.
    // SAFETY: same bounds and unreaped-child invariant verified immediately above.
    unsafe {
        libc::kill(group, libc::SIGKILL);
    }
    true
}

fn terminate_isolated_browser(child: &mut dyn IsolatedBrowserProcess, owned_pid: Option<i64>) {
    #[cfg(unix)]
    {
        let _ = owned_pid;
        // The isolated browser is spawned as its own process group. Chrome
        // fans out into renderer/utility descendants, so killing only the
        // root Child can leave profile writers or helpers alive after cleanup.
        terminate_process_group(child.id(), ISOLATED_BROWSER_SIGTERM_GRACE);
    }
    #[cfg(target_os = "windows")]
    if let Some(owned_pid) = owned_pid.filter(|pid| *pid != i64::from(child.id())) {
        // Edge on Windows ARM may use a short-lived launcher process and
        // transfer the browser role to a descendant. The listener owner
        // was attested inside that driver-spawned process tree, so reap
        // that exact process tree when its owning session ends.
        let _ = Command::new("taskkill.exe")
            .args(["/PID", &owned_pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    let _ = owned_pid;
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
    }
    let _ = child.wait();
}

/// Non-blocking exit check matching `ManagedChild::try_wait`: on Unix, once
/// the leader exits, terminate the rest of its process group while the zombie
/// still pins its PID/PGID before reaping it.
fn try_wait_isolated_browser(
    child: &mut dyn IsolatedBrowserProcess,
) -> std::io::Result<Option<ExitStatus>> {
    #[cfg(unix)]
    {
        let pid = child.id();
        if crate::process::process_group_target(pid).is_some() {
            match crate::process::leader_exited(pid, false) {
                Ok(false) => return Ok(None),
                Ok(true) => {
                    terminate_process_group(pid, Duration::ZERO);
                }
                Err(_) => {}
            }
        }
    }
    child.try_wait()
}

pub(crate) struct ManagedBrowser {
    child: Box<dyn IsolatedBrowserProcess>,
    owned_pid: i64,
    /// The launched process instance; `None` when it could not be attested,
    /// which never proves ownership.
    fingerprint: Option<super::types::ProcessFingerprint>,
    /// The isolated browser's DevTools WebSocket URL, when known. Evicted from
    /// `CdpPool` when reaped so its socket does not linger in `CLOSE_WAIT`.
    endpoint_ws_url: Option<String>,
    profile: PathBuf,
    delete_profile: bool,
    marker: ProfileMarker,
    owner_sessions: Vec<String>,
}

impl Drop for ManagedBrowser {
    fn drop(&mut self) {
        terminate_isolated_browser(self.child.as_mut(), Some(self.owned_pid));
        if self.delete_profile {
            remove_owned_profile_as_browser(self.child.as_ref(), &self.profile, &self.marker);
        }
    }
}

pub(crate) type ManagedBrowsers = Mutex<Vec<ManagedBrowser>>;

fn profile_root() -> Result<PathBuf, BrowserRefusal> {
    if let Some(root) = std::env::var_os("CUA_DRIVER_BROWSER_PROFILE_ROOT") {
        return Ok(PathBuf::from(root));
    }
    #[cfg(target_os = "windows")]
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|path| path.join("CuaDriver").join("BrowserProfiles"));
    #[cfg(target_os = "macos")]
    let root = std::env::var_os("HOME").map(PathBuf::from).map(|path| {
        path.join("Library")
            .join("Application Support")
            .join("CuaDriver")
            .join("BrowserProfiles")
    });
    #[cfg(all(unix, not(target_os = "macos")))]
    let root = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|path| path.join(".local").join("state"))
        })
        .map(|path| path.join("cua-driver").join("browser-profiles"));
    root.ok_or_else(|| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            "could not resolve the current user's driver-owned profile directory",
        )
    })
}

fn read_profile_marker(path: &Path) -> Option<ProfileMarker> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return None;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return None;
    }
    let Ok(bytes) = fs::read(path.join(PROFILE_MARKER)) else {
        return None;
    };
    serde_json::from_slice::<ProfileMarker>(&bytes)
        .ok()
        .filter(|marker| marker.schema == PROFILE_SCHEMA)
}

fn profile_matches_marker(path: &Path, expected: &ProfileMarker) -> bool {
    read_profile_marker(path).is_some_and(|marker| marker == *expected)
}

fn cleanup_created_profile(profile: &PreparedProfile) {
    if profile.delete_on_cleanup && profile_matches_marker(&profile.path, &profile.marker) {
        let _ = fs::remove_dir_all(&profile.path);
    }
}

/// Remove a driver-owned profile after its browser ran. The browser could
/// write the profile, so the marker proof and the recursive removal both use
/// the browser's authority; a failure to assume it leaves the profile behind.
fn remove_owned_profile_as_browser(
    browser: &dyn IsolatedBrowserProcess,
    path: &Path,
    marker: &ProfileMarker,
) {
    let _ = browser.with_browser_file_authority(&mut || {
        if profile_matches_marker(path, marker) {
            let _ = fs::remove_dir_all(path);
        }
    });
}

fn cleanup_created_profile_as_browser(
    browser: &mut dyn IsolatedBrowserProcess,
    profile: &PreparedProfile,
) {
    terminate_isolated_browser(browser, None);
    if profile.delete_on_cleanup {
        remove_owned_profile_as_browser(browser, &profile.path, &profile.marker);
    }
}

#[cfg(target_os = "linux")]
fn configure_linux_isolated_browser_command(
    command: &mut Command,
    native_wayland: bool,
    sandbox: LinuxBrowserSandbox,
) {
    command.arg("--password-store=basic");
    if native_wayland {
        command.arg("--ozone-platform=wayland");
    }
    match sandbox {
        LinuxBrowserSandbox::Full => {}
        LinuxBrowserSandbox::NoSeccomp => {
            command.arg("--disable-seccomp-filter-sandbox");
        }
        LinuxBrowserSandbox::None => {
            command.arg("--no-sandbox");
        }
    }
}

/// Chromium switch that keeps a macOS browser away from the login keychain.
///
/// Chromium encrypts cookies and saved passwords with a key it reads from the
/// "<Browser> Safe Storage" keychain item. Reading that item shows a
/// SecurityAgent prompt whenever the launched binary is not on the item's
/// access list or the keychain is locked, and every new process asks again,
/// so repeated launches pile up prompts the user never asked for. A
/// driver-owned profile holds no user data, so it uses Chromium's in-memory
/// mock keychain instead (Playwright does the same). This is the macOS
/// counterpart of `--password-store=basic` on Linux.
///
/// Never pass it to the user's own profile: its stored secrets are encrypted
/// with the real key and would become unreadable. Existing profiles are only
/// ever attached to their running browser, never launched by the driver.
#[cfg(any(target_os = "macos", test))]
const MACOS_MOCK_KEYCHAIN_SWITCH: &str = "--use-mock-keychain";

#[cfg(target_os = "macos")]
fn configure_macos_isolated_browser_command(command: &mut Command) {
    command.arg(MACOS_MOCK_KEYCHAIN_SWITCH);
}

/// How much of Chromium's own sandbox the runtime carries. The image decides
/// (libs/images/common/desktop/browser-sandbox.sh writes the variables into
/// the session environment); nothing is guessed here.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinuxBrowserSandbox {
    /// Namespaces and seccomp-bpf, as shipped.
    Full,
    /// gVisor on arm64: namespaces work, the renderer's seccomp-bpf filter
    /// kills every tab, so only that layer goes off.
    NoSeccomp,
    /// No unprivileged user namespaces (a container under docker's default
    /// seccomp profile): the container boundary is the sandbox.
    None,
}

#[cfg(target_os = "linux")]
fn linux_browser_sandbox(var: impl Fn(&str) -> Option<String>) -> LinuxBrowserSandbox {
    let on = |name: &str| var(name).as_deref() == Some("1");
    // CUA_E2E_BROWSER_NO_SANDBOX is the older test spelling.
    if on("CUA_DRIVER_BROWSER_NO_SANDBOX") || on("CUA_E2E_BROWSER_NO_SANDBOX") {
        LinuxBrowserSandbox::None
    } else if on("CUA_DRIVER_BROWSER_NO_SECCOMP_SANDBOX") {
        LinuxBrowserSandbox::NoSeccomp
    } else {
        LinuxBrowserSandbox::Full
    }
}

/// The launch command for a driver-owned isolated browser on `profile`.
///
/// Refuses any directory that is not a driver-owned profile directly under
/// `root`. The switches the launch adds (a mock keychain on macOS, a
/// plain-text password store on Linux) would make a real profile's stored
/// cookies and passwords unreadable, and the user's own profile is only ever
/// attached to its already-running browser (`strategy=existing_profile`),
/// never launched or relaunched by the driver.
fn driver_owned_browser_command(
    executable: &str,
    root: &Path,
    profile: &PreparedProfile,
    managed_extensions: bool,
) -> Result<Command, BrowserRefusal> {
    let under_root = profile.path.parent() == Some(root);
    if !under_root || !profile_matches_marker(&profile.path, &profile.marker) {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            "refusing to launch a browser on a profile that is not proven driver-owned; \
             attach to the user's own browser with strategy=existing_profile instead",
        ));
    }
    Ok(isolated_browser_command(
        executable,
        &profile.path,
        managed_extensions,
    ))
}

/// Consecutive failed isolated launches allowed before the driver backs off.
const LAUNCH_FAILURES_BEFORE_BACKOFF: u32 = 3;
/// First back-off once [`LAUNCH_FAILURES_BEFORE_BACKOFF`] is reached; it
/// doubles with each further failure up to [`LAUNCH_MAX_BACKOFF`].
const LAUNCH_FIRST_BACKOFF: Duration = Duration::from_secs(30);
const LAUNCH_MAX_BACKOFF: Duration = Duration::from_secs(10 * 60);

/// Circuit breaker for driver-owned isolated browser launches.
///
/// A browser that crashes at start, never becomes ready, or blocks on an OS
/// prompt would otherwise be launched again on every retry, leaving one more
/// process (and, on macOS, one more prompt) behind each time. After
/// [`LAUNCH_FAILURES_BEFORE_BACKOFF`] consecutive failures, launches are
/// refused with a clear error until an exponential back-off has passed; then
/// one attempt is let through, and a success resets the count. An OS security
/// prompt opens the breaker at once: retrying cannot answer it.
#[derive(Default)]
pub(crate) struct IsolatedLaunchBreaker {
    state: Mutex<LaunchBreakerState>,
}

#[derive(Default)]
struct LaunchBreakerState {
    consecutive_failures: u32,
    open_until: Option<Instant>,
    last_failure: Option<String>,
}

/// How an isolated launch failed, for [`IsolatedLaunchBreaker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaunchFailure {
    /// The browser failed to start, exited, or never became ready.
    Browser,
    /// An OS security prompt appeared; no retry can succeed until a person
    /// deals with it.
    SecurityPrompt,
}

fn launch_backoff(consecutive_failures: u32) -> Duration {
    let doublings = consecutive_failures.saturating_sub(LAUNCH_FAILURES_BEFORE_BACKOFF);
    LAUNCH_FIRST_BACKOFF
        .checked_mul(1u32.checked_shl(doublings).unwrap_or(u32::MAX))
        .unwrap_or(LAUNCH_MAX_BACKOFF)
        .min(LAUNCH_MAX_BACKOFF)
}

impl IsolatedLaunchBreaker {
    fn admit(&self, now: Instant) -> Result<(), BrowserRefusal> {
        let state = self.state.lock().unwrap();
        let Some(open_until) = state.open_until.filter(|until| now < *until) else {
            return Ok(());
        };
        let retry_after = open_until.duration_since(now).as_secs().max(1);
        let last = state.last_failure.as_deref().unwrap_or("unknown");
        Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            format!(
                "Cua Driver stopped launching isolated browsers after {} failed launches in a row \
                 (last failure: {last}). Fix the cause before retrying; the next launch is \
                 allowed in {retry_after}s.",
                state.consecutive_failures
            ),
        )
        .with_detail(serde_json::json!({
            "reason": "isolated_launch_backoff",
            "consecutive_failures": state.consecutive_failures,
            "retry_after_seconds": retry_after,
            "last_failure": last,
        })))
    }

    fn record_success(&self) {
        *self.state.lock().unwrap() = LaunchBreakerState::default();
    }

    fn record_failure(&self, now: Instant, failure: LaunchFailure, message: &str) {
        let mut state = self.state.lock().unwrap();
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        if failure == LaunchFailure::SecurityPrompt {
            state.consecutive_failures = state
                .consecutive_failures
                .max(LAUNCH_FAILURES_BEFORE_BACKOFF);
        }
        state.last_failure = Some(message.to_owned());
        if state.consecutive_failures >= LAUNCH_FAILURES_BEFORE_BACKOFF {
            state.open_until = Some(now + launch_backoff(state.consecutive_failures));
        }
    }
}

const SECURITY_PROMPT_REASON_OPEN: &str = "security_prompt_open";
const SECURITY_PROMPT_REASON_APPEARED: &str = "security_prompt_appeared";

/// Refusal for an isolated launch stopped by an OS security prompt (on macOS,
/// a SecurityAgent window such as "wants to use your confidential information
/// stored in ... in your keychain"). The driver never answers such prompts.
fn security_prompt_refusal(already_open: bool) -> BrowserRefusal {
    let (reason, message) = if already_open {
        (
            SECURITY_PROMPT_REASON_OPEN,
            "A Keychain or password prompt is open, so Cua \
             Driver did not launch a browser: another launch could add another prompt. Cua Driver \
             never answers these prompts. Ask the user to deal with it (Deny is safe for a \
             browser's Safe Storage prompt), then retry.",
        )
    } else {
        (
            SECURITY_PROMPT_REASON_APPEARED,
            "A Keychain or password prompt appeared while Cua \
             Driver was launching an isolated browser, so it stopped that browser and will not \
             retry for now. Cua Driver launches isolated browsers with a mock keychain on macOS, \
             so this browser build ignored that switch or another process raised the prompt. Cua \
             Driver never answers these prompts. Ask the user to deal with it (Deny is safe for a \
             browser's Safe Storage prompt).",
        )
    };
    BrowserRefusal::new(BrowserRefusalCode::BrowserRouteUnavailable, message)
        .with_detail(serde_json::json!({ "reason": reason }))
}

/// Switches that keep a driver-owned profile free of extensions and of the
/// background fetches that install and update them. They also stop Chromium
/// from installing extensions the administrator forces through managed
/// policy, and remove one a named profile already has, so a launch whose
/// browser has such a policy leaves them out (trycua/cua#5501).
const EXTENSION_AND_BACKGROUND_SWITCHES: [&str; 3] = [
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-extensions",
];

/// `managed_extensions` is true when the administrator forces extensions on
/// this browser ([`super::platform::BrowserPlatform::managed_extension_policy`]).
fn isolated_browser_command(executable: &str, profile: &Path, managed_extensions: bool) -> Command {
    let mut command = Command::new(executable);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-default-apps");
    if !managed_extensions {
        command.args(EXTENSION_AND_BACKGROUND_SWITCHES);
    }
    #[cfg(target_os = "windows")]
    command
        .arg("--window-position=40,40")
        .arg("--window-size=900,640");
    #[cfg(target_os = "linux")]
    {
        let native_wayland = std::env::var("XDG_SESSION_TYPE")
            .is_ok_and(|session| session.eq_ignore_ascii_case("wayland"))
            && std::env::var_os("WAYLAND_DISPLAY").is_some()
            && std::env::var_os("DISPLAY").is_none();
        let sandbox = linux_browser_sandbox(|name| std::env::var(name).ok());
        configure_linux_isolated_browser_command(&mut command, native_wayland, sandbox);
    }
    #[cfg(target_os = "macos")]
    configure_macos_isolated_browser_command(&mut command);
    let stderr = if std::env::var_os("CUA_E2E_BROWSER_STDERR").is_some() {
        Stdio::inherit()
    } else {
        Stdio::null()
    };
    command
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    command
}

fn clean_spawn_exit_can_be_launcher_handoff(status: &ExitStatus) -> bool {
    #[cfg(target_os = "windows")]
    {
        status.success()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = status;
        false
    }
}

fn write_profile_marker(path: &Path, marker: &ProfileMarker) -> Result<(), BrowserRefusal> {
    let marker_path = path.join(PROFILE_MARKER);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&marker_path).map_err(|error| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            format!("could not create the isolated profile ownership marker: {error}"),
        )
    })?;
    let bytes = serde_json::to_vec(marker).expect("serialize profile marker");
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("could not persist the isolated profile ownership marker: {error}"),
            )
        })
}

fn prepare_profile(profile: &PrepareProfile) -> Result<PreparedProfile, BrowserRefusal> {
    validate_profile(profile)?;
    let root = profile_root()?;
    fs::create_dir_all(&root).map_err(|error| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            format!("could not create the driver-owned profile root: {error}"),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).map_err(|error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("could not restrict the driver-owned profile root: {error}"),
            )
        })?;
    }
    let root_metadata = fs::symlink_metadata(&root).map_err(|error| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            format!("could not inspect the driver-owned profile root: {error}"),
        )
    })?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            "the driver-owned profile root is not a real directory",
        ));
    }
    let leaf = match profile.mode {
        PrepareProfileMode::IsolatedNew => format!("isolated-{}", uuid::Uuid::new_v4()),
        PrepareProfileMode::IsolatedNamed => profile.name.clone().expect("validated profile name"),
    };
    let path = root.join(leaf);
    let marker = ProfileMarker {
        schema: PROFILE_SCHEMA.to_owned(),
        mode: profile.mode,
        name: profile.name.clone(),
    };
    let created = if path.exists() {
        if profile.mode != PrepareProfileMode::IsolatedNamed
            || !profile_matches_marker(&path, &marker)
        {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                "the requested profile directory exists but is not proven driver-owned",
            ));
        }
        false
    } else {
        fs::create_dir(&path).map_err(|error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("could not create an isolated browser profile: {error}"),
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o700)) {
                let _ = fs::remove_dir(&path);
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    format!("could not restrict the isolated browser profile: {error}"),
                ));
            }
        }
        let is_empty = fs::read_dir(&path)
            .map_err(|error| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    format!("could not verify the isolated browser profile: {error}"),
                )
            })?
            .next()
            .is_none();
        if !is_empty {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                "new isolated browser profile was not empty",
            ));
        }
        if let Err(error) = write_profile_marker(&path, &marker) {
            let _ = fs::remove_dir(&path);
            return Err(error);
        }
        true
    };
    Ok(PreparedProfile {
        path,
        created,
        delete_on_cleanup: profile.mode == PrepareProfileMode::IsolatedNew,
        marker,
    })
}

async fn is_security_prompt_open(platform: &Arc<dyn super::platform::BrowserPlatform>) -> bool {
    let platform = Arc::clone(platform);
    crate::desktop_state::spawn_blocking(move || platform.security_prompt_open())
        .await
        .unwrap_or(false)
}

async fn wait_for_spawned_endpoint(
    child: &mut dyn IsolatedBrowserProcess,
    profile: &Path,
    platform: &Arc<dyn super::platform::BrowserPlatform>,
) -> Result<OwnedEndpoint, BrowserRefusal> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let port_file = profile.join("DevToolsActivePort");
    let mut observed_clean_launcher_exit = false;
    loop {
        // A browser waiting on a keychain prompt can sit there until the
        // timeout; stop as soon as the prompt shows instead.
        if is_security_prompt_open(platform).await {
            return Err(security_prompt_refusal(false));
        }
        if let Some(status) = try_wait_isolated_browser(child).map_err(|error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("could not inspect the isolated browser process: {error}"),
            )
        })? {
            if clean_spawn_exit_can_be_launcher_handoff(&status) {
                // Edge on Windows ARM can transfer the browser role to a
                // descendant and let its launcher exit successfully. Keep
                // waiting for the driver-owned profile's port file; the live
                // listener and its descendant ownership are attested below.
                observed_clean_launcher_exit = true;
            } else {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    format!("isolated browser exited before exposing DevTools ({status})"),
                ));
            }
        }
        let mut port_file_text = None;
        child
            .with_browser_file_authority(&mut || {
                port_file_text = fs::read_to_string(&port_file).ok();
            })
            .map_err(|error| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    format!(
                        "could not read the isolated browser profile with the browser's token: {error}"
                    ),
                )
            })?;
        if let Some(text) = port_file_text {
            let mut lines = text.lines();
            if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                if let Ok(port) = port.parse::<u16>() {
                    if path.starts_with("/devtools/browser/")
                        && tokio::net::TcpStream::connect(("127.0.0.1", port))
                            .await
                            .is_ok()
                    {
                        return Ok(OwnedEndpoint {
                            ws_url: format!("ws://127.0.0.1:{port}{path}"),
                            http_port: Some(port),
                            transport: super::types::EndpointTransport::SpawnedExact,
                            ownership: EndpointOwnershipProof {
                                method: EndpointOwnershipMethod::SpawnedByDriver,
                                owner_pid: i64::from(child.id()),
                                listener_pid: None,
                                detail: Some(
                                    "driver-spawned process and private profile port file"
                                        .to_owned(),
                                ),
                            },
                        });
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                if observed_clean_launcher_exit {
                    "isolated browser launcher exited cleanly, but its process tree did not expose a loopback DevTools endpoint before timeout"
                } else {
                    "isolated browser did not expose a loopback DevTools endpoint before timeout"
                },
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn attest_spawned_endpoint(
    engine: &BrowserEngine,
    child_pid: i64,
    profile_endpoint: OwnedEndpoint,
) -> Result<OwnedEndpoint, BrowserRefusal> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(live) = engine
            .platform
            .discover_spawned_endpoint(child_pid, &profile_endpoint.ws_url)
            .await?
        {
            if live.http_port == profile_endpoint.http_port
                && live.ws_url == profile_endpoint.ws_url
            {
                let runtime_pid = spawned_runtime_pid(&live.ownership);
                return Ok(OwnedEndpoint {
                    ws_url: live.ws_url,
                    http_port: live.http_port,
                    transport: super::types::EndpointTransport::SpawnedExact,
                    ownership: EndpointOwnershipProof {
                        method: EndpointOwnershipMethod::SpawnedByDriver,
                        // The platform already proved the exact listener is in
                        // child_pid's process tree. Promote that live process
                        // to the prepared-browser identity so ARM64 launcher
                        // handoffs remain bindable and reapable. Later Windows
                        // reproof normalizes ownership to this stable pid while
                        // retaining any new exact listener separately.
                        owner_pid: runtime_pid,
                        listener_pid: live.ownership.listener_pid,
                        detail: Some(if runtime_pid == child_pid {
                            "driver-owned profile port file plus live loopback socket owner"
                                .to_owned()
                        } else {
                            "driver-owned profile port file plus live loopback socket owner promoted from a short-lived launcher process"
                                    .to_owned()
                        }),
                    },
                });
            }
        }
        if Instant::now() >= deadline {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                "the isolated browser profile endpoint did not match live loopback socket ownership",
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn spawned_runtime_pid(ownership: &EndpointOwnershipProof) -> i64 {
    ownership.listener_pid.unwrap_or(ownership.owner_pid)
}

impl BrowserEngine {
    /// Whether `pid` is a browser this engine launched for `session` and is
    /// still the same process instance. A pid alone is not proof: it can be
    /// reused once the launched browser exits.
    pub(crate) async fn is_driver_owned_pid_for_session(&self, session: &str, pid: i64) -> bool {
        let launched = self
            .managed_browsers
            .lock()
            .unwrap()
            .iter()
            .find(|browser| {
                browser.owned_pid == pid
                    && browser.owner_sessions.iter().any(|owner| owner == session)
            })
            .and_then(|browser| browser.fingerprint.clone());
        let Some(launched) = launched else {
            return false;
        };
        self.platform
            .process_fingerprint(pid)
            .await
            .is_ok_and(|current| launched.matches(&current))
    }

    pub(crate) fn cleanup_prepared_session(&self, session: &str) {
        // The store is shared with the registry, which owns the session's
        // other launch records. Drop only the browsers reaped here, so none
        // of their pids outlives its process.
        let reaped = {
            let mut browsers = self.managed_browsers.lock().unwrap();
            let (reaped, kept) = std::mem::take(&mut *browsers)
                .into_iter()
                .partition::<Vec<_>, _>(|browser| {
                    let Some((public_session, rest)) = browser.owner_sessions.split_first() else {
                        return false;
                    };
                    public_session == session
                        || (rest.iter().any(|owner| owner == session)
                            && !matches!(
                                crate::session::episode_status(public_session),
                                crate::session::EpisodeStatus::Live(_)
                                    | crate::session::EpisodeStatus::Ending(_)
                            ))
                });
            *browsers = kept;
            reaped
        };
        let mut evicted_urls = Vec::new();
        for browser in &reaped {
            if let Some(ws_url) = &browser.endpoint_ws_url {
                evicted_urls.push(ws_url.clone());
            }
            let Some(fingerprint) = &browser.fingerprint else {
                continue;
            };
            for owner in &browser.owner_sessions {
                self.protected_resource_ownership
                    .remove_process(owner, fingerprint);
            }
        }
        drop(reaped);
        for ws_url in evicted_urls {
            if !self.pool.try_evict(&ws_url) {
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    let pool = self.pool.shared_handle();
                    runtime.spawn(async move {
                        pool.evict(&ws_url).await;
                    });
                } else {
                    tracing::warn!(
                        ws_url = %ws_url,
                        "CDP pool lock was contended outside a Tokio runtime; could not evict reaped browser socket"
                    );
                }
            }
        }
    }

    pub(crate) async fn prepare_browser(
        &self,
        request: PrepareRequest,
    ) -> Result<PrepareOutcome, BrowserRefusal> {
        if request.strategy == Some(PrepareStrategy::ExistingProfile) {
            return self.attach_existing_profile(request).await;
        }
        if request.strategy.is_some() {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                "the requested browser preparation strategy is unsupported",
            ));
        }

        if request.pid.is_some() {
            match self.platform.prepare_endpoint(request.clone()).await {
                Ok(mut outcome) => {
                    if outcome.prepared_pid.is_none() {
                        outcome.prepared_pid = outcome
                            .endpoint
                            .as_ref()
                            .map(|endpoint| endpoint.ownership.owner_pid);
                    }
                    return Ok(outcome);
                }
                Err(error) if error.code != BrowserRefusalCode::BrowserRequiresSetup => {
                    return Err(error)
                }
                Err(_) => {}
            }
        }

        if !request.allow_launch {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserRequiresSetup,
                "no owned endpoint is available; pass allow_launch=true with an isolated profile and verified approval",
            ));
        }
        let profile_request = request.profile.as_ref().ok_or_else(|| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserConsentRequired,
                "acting setup requires profile.mode=isolated_new or isolated_named",
            )
        })?;
        validate_profile(profile_request)?;
        let executable = if let Some(pid) = request.pid {
            let classification = self.platform.classify_browser(pid).await?;
            if !classification.supports_cdp
                || classification.engine != BrowserEngineFamily::Chromium
            {
                return Err(unsupported_engine_refusal(
                    &classification,
                    "prepare_isolated_profile",
                ));
            }
            self.platform
                .process_fingerprint(pid)
                .await?
                .executable
                .ok_or_else(|| {
                    BrowserRefusal::new(
                        BrowserRefusalCode::BrowserRouteUnavailable,
                        "could not prove the requested browser executable for isolated launch",
                    )
                })?
        } else {
            self.platform.isolated_browser_executable()?
        };
        self.isolated_launch_breaker.admit(Instant::now())?;
        // Never add a browser while an OS security prompt is waiting: each
        // launch that reads a keychain secret would stack another one.
        if is_security_prompt_open(&self.platform).await {
            return Err(security_prompt_refusal(true));
        }
        let managed_extension_policy = self.platform.managed_extension_policy(&executable);
        if let Some(source) = &managed_extension_policy {
            tracing::info!(
                %source,
                "managed policy forces browser extensions; the isolated launch keeps extensions on"
            );
        }
        let prepared_profile = prepare_profile(profile_request)?;
        let command = match driver_owned_browser_command(
            &executable,
            &profile_root()?,
            &prepared_profile,
            managed_extension_policy.is_some(),
        ) {
            Ok(command) => command,
            Err(error) => {
                cleanup_created_profile(&prepared_profile);
                return Err(error);
            }
        };
        let previous_front = DesktopMode::prior(|| self.platform.frontmost_app_pid());
        let mut child = match self
            .platform
            .spawn_isolated_browser(command, &prepared_profile.path)
        {
            Ok(child) => child,
            Err(error) => {
                cleanup_created_profile(&prepared_profile);
                self.isolated_launch_breaker.record_failure(
                    Instant::now(),
                    LaunchFailure::Browser,
                    &error.message,
                );
                return Err(error);
            }
        };
        let child_pid = i64::from(child.id());
        let previous_front = previous_front.filter(|front| *front != child_pid);
        let foreground_watch =
            DesktopMode::prior(|| self.platform.watch_browser_foreground(child_pid));
        let launched =
            match wait_for_spawned_endpoint(child.as_mut(), &prepared_profile.path, &self.platform)
                .await
            {
                Ok(endpoint) => {
                    match attest_spawned_endpoint(self, child_pid, endpoint).await {
                        Ok(endpoint) => {
                            // Chromium reads its keychain secret during startup; a
                            // prompt that showed up just before DevTools answered
                            // still stops this launch.
                            if is_security_prompt_open(&self.platform).await {
                                Err(security_prompt_refusal(false))
                            } else {
                                Ok(endpoint)
                            }
                        }
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            };
        let runtime_pid = launched
            .as_ref()
            .ok()
            .map(|endpoint| endpoint.ownership.owner_pid);
        let (mut child, launch_fg) = if DesktopMode::foreground() {
            (child, IsolatedLaunchForeground::default())
        } else {
            tokio::task::spawn_blocking(move || {
                let report = child.finish_launch_foreground(runtime_pid);
                (child, report)
            })
            .await
            .expect("isolated launch foreground task panicked")
        };
        let watch_saw = foreground_watch.is_some_and(|watch| watch.finish());
        let (foregrounded_window, restored_frontmost_app) = finalize_isolated_launch_foreground(
            &self.platform,
            previous_front,
            child_pid,
            runtime_pid,
            launch_fg,
            watch_saw,
        )
        .await;
        let endpoint = match launched {
            Ok(endpoint) => {
                self.isolated_launch_breaker.record_success();
                endpoint
            }
            Err(mut error) => {
                cleanup_created_profile_as_browser(child.as_mut(), &prepared_profile);
                if foregrounded_window || restored_frontmost_app {
                    if error.detail.is_none() {
                        error.detail = Some(serde_json::json!({}));
                    }
                    let mut result: Result<PrepareOutcome, BrowserRefusal> = Err(error);
                    note_attach_foreground(
                        &mut result,
                        foregrounded_window,
                        Some(restored_frontmost_app),
                    );
                    error = result.unwrap_err();
                }
                let failure = if error
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["reason"].as_str())
                    == Some(SECURITY_PROMPT_REASON_APPEARED)
                {
                    LaunchFailure::SecurityPrompt
                } else {
                    LaunchFailure::Browser
                };
                self.isolated_launch_breaker.record_failure(
                    Instant::now(),
                    failure,
                    &error.message,
                );
                return Err(error);
            }
        };
        let prepared_pid = endpoint.ownership.owner_pid;
        let mut owner_sessions = vec![request.session];
        if let Some(transport_session) = request.transport_session {
            if !owner_sessions.contains(&transport_session) {
                owner_sessions.push(transport_session);
            }
        }
        let fingerprint = self.platform.process_fingerprint(prepared_pid).await.ok();
        if let Some(fingerprint) = &fingerprint {
            for owner in &owner_sessions {
                self.protected_resource_ownership
                    .mark_driver_owned_process(owner, fingerprint.clone());
            }
        }
        self.managed_browsers.lock().unwrap().push(ManagedBrowser {
            child,
            owned_pid: prepared_pid,
            fingerprint,
            endpoint_ws_url: Some(endpoint.ws_url.clone()),
            profile: prepared_profile.path,
            delete_profile: prepared_profile.delete_on_cleanup,
            marker: prepared_profile.marker,
            owner_sessions,
        });
        Ok(PrepareOutcome {
            action: PrepareAction::LaunchedIsolatedBrowser,
            endpoint: Some(endpoint),
            message: "Launched a separate driver-owned isolated Chromium process; no existing browser process was modified or terminated.".to_owned(),
            prepared_pid: Some(prepared_pid),
            side_effects: PrepareSideEffects {
                launched_browser: true,
                created_profile: prepared_profile.created,
                reused_driver_profile: !prepared_profile.created,
                foregrounded_window,
                restored_frontmost_app,
                ..PrepareSideEffects::default()
            },
            attachment: None,
        })
    }

    /// Close the prompt left by a connection this attempt abandoned, and
    /// record what happened on the refusal. The browser keeps that prompt
    /// after the connection closes; approving it then would attach nothing.
    async fn close_abandoned_consent_prompt(
        &self,
        pid: i64,
        window_id: u64,
        mut error: BrowserRefusal,
    ) -> BrowserRefusal {
        let closed = match self
            .platform
            .dismiss_abandoned_existing_profile_consent(pid, window_id)
            .await
        {
            Ok(closed) => serde_json::json!({ "closed": closed }),
            Err(failure) => serde_json::json!({ "closed": false, "error": failure }),
        };
        let mut detail = match error.detail.take() {
            Some(serde_json::Value::Object(detail)) => detail,
            Some(cause) => {
                let mut detail = serde_json::Map::new();
                detail.insert("cause".to_owned(), cause);
                detail
            }
            None => serde_json::Map::new(),
        };
        detail.insert("abandoned_consent_prompt".to_owned(), closed);
        error.detail = Some(serde_json::Value::Object(detail));
        error
    }

    /// Existing-profile attachment, plus the foreground bookkeeping around
    /// it: with `delivery_mode:"foreground"`, the app that was in front
    /// before the call is brought back once the browser's setup and consent
    /// prompt are done, instead of leaving the browser in front.
    async fn attach_existing_profile(
        &self,
        request: PrepareRequest,
    ) -> Result<PrepareOutcome, BrowserRefusal> {
        if DesktopMode::foreground() && request.foreground {
            return self.attach_existing_profile_checked(request, false).await;
        }
        let browser_pid = request.pid;
        // Where the platform can guard it (macOS: the browser window is on
        // another Space), attach in the background under the guard instead of
        // refusing.
        let background_guard = match (browser_pid, request.window_id) {
            (Some(pid), Some(window_id))
                if !request.foreground
                    && self
                        .platform
                        .existing_profile_attach_background_limitation()
                        .is_some()
                    && self.platform.frontmost_app_pid() != Some(pid) =>
            {
                self.platform.guard_background_attach(pid, window_id)
            }
            _ => None,
        };
        let guarded = background_guard.is_some();
        let previous_front = match browser_pid {
            Some(pid) if request.foreground || guarded => self
                .platform
                .frontmost_app_pid()
                .filter(|front| *front != pid),
            _ => None,
        };
        // The browser may bring itself forward on its own (Chrome does to show
        // its consent prompt), outside any setup step that reports it. That
        // includes a browser that was in front when the call started, if the
        // user switches away before it comes forward again.
        let foreground_watch =
            browser_pid.and_then(|pid| self.platform.watch_browser_foreground(pid));
        let mut result = self.attach_existing_profile_checked(request, guarded).await;
        // The guard knows of every activation it reverted; the watch also sees
        // ones that ended without it.
        let mut came_forward = false;
        for watch in [background_guard, foreground_watch].into_iter().flatten() {
            came_forward |= watch.finish();
        }
        let restored = match (previous_front, browser_pid) {
            (Some(previous), Some(pid)) => {
                came_forward |= self.platform.frontmost_app_pid() == Some(pid);
                Some(self.platform.restore_frontmost_app(previous, pid))
            }
            _ => None,
        };
        note_attach_foreground(&mut result, came_forward, restored);
        result
    }

    /// Refuse a background attachment the platform cannot make without
    /// bringing the browser in front of the user's app. Runs after the
    /// read-only target proofs and before setup or any WebSocket connection,
    /// so a refusal has no visible effect.
    fn existing_profile_background_check(
        &self,
        pid: i64,
        foreground: bool,
    ) -> Result<(), BrowserRefusal> {
        if foreground {
            return Ok(());
        }
        let Some(limitation) = self
            .platform
            .existing_profile_attach_background_limitation()
        else {
            return Ok(());
        };
        let frontmost = self.platform.frontmost_app_pid();
        if frontmost == Some(pid) {
            return Ok(());
        }
        Err(BrowserRefusal::new(
            BrowserRefusalCode::BackgroundUnavailable,
            format!(
                "{limitation}, so attaching now would bring the browser in front of the app the \
                 user is working in. Nothing was changed, and browser_prepare is optional: \
                 use get_window_state on the browser window and act through its accessibility \
                 tree (set_value, click by element token), which needs no attachment. If the \
                 first read shows only browser chrome, read the window again. A browser window \
                 on another Space than the user's also attaches in the background. Retry with \
                 delivery_mode:\"foreground\" only when nobody is using this screen or the \
                 user agreed to the browser coming forward; the driver then brings the user's \
                 app back."
            ),
        )
        .with_detail(serde_json::json!({
            "limitation": limitation,
            "browser_pid": pid,
            "frontmost_pid": frontmost,
            "alternative_delivery_mode": "foreground",
            "background_attach_requires": "browser_window_on_another_space",
            "visible_effects": false,
        })))
    }

    async fn attach_existing_profile_checked(
        &self,
        request: PrepareRequest,
        guarded: bool,
    ) -> Result<PrepareOutcome, BrowserRefusal> {
        enum ConsentPath {
            Protected,
            BoundedManifest,
            LaunchGrant,
            Unrestricted,
        }

        let pid = request.pid.ok_or_else(|| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserConsentRequired,
                "strategy=existing_profile requires an exact pid approval anchor",
            )
        })?;
        let window_id = request.window_id.ok_or_else(|| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserConsentRequired,
                "strategy=existing_profile requires an exact window_id approval anchor",
            )
        })?;
        let mode = crate::tool::current_dispatch_authorization_context()
            .map(|context| context.mode())
            .map(Ok)
            .unwrap_or_else(crate::authorization::configured_permission_mode)
            .map_err(|error| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserConsentRequired,
                    format!("permission mode is unavailable: {error}"),
                )
            })?;
        let consent_path = if mode == crate::authorization::PermissionMode::Unrestricted {
            ConsentPath::Unrestricted
        } else if mode == crate::authorization::PermissionMode::Bounded {
            let context = crate::tool::current_dispatch_authorization_context().ok_or_else(|| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "bounded existing-profile attachment requires a live session authorization context",
                )
            })?;
            let manifest = context.capability_manifest().ok_or_else(|| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "bounded existing-profile attachment requires an approved capability manifest",
                )
            })?;
            manifest
                .authorize_call(
                    "browser_prepare",
                    &serde_json::json!({
                        "pid": pid,
                        "window_id": window_id,
                        "strategy": {"kind": "existing_profile"},
                    }),
                )
                .map_err(|message| {
                    BrowserRefusal::new(BrowserRefusalCode::BrowserConsentRequired, message)
                })?;
            ConsentPath::BoundedManifest
        } else if crate::authorization::launch_grant_enabled("existing_profile") {
            ConsentPath::LaunchGrant
        } else if self.approval_broker.provider_id().is_some() {
            ConsentPath::Protected
        } else {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserConsentRequired,
                "existing-profile attachment in standard mode requires --grant existing-profile or an embedding authorization host; bounded mode requires a matching manifest. The running driver was started without the grant, and a grant cannot be added to it: the person who owns this computer can stop it (cua-driver stop) and start it again with the grant, for example by adding --grant existing-profile to the cua-driver mcp command in the MCP client configuration",
            )
            .with_detail(serde_json::json!({
                "reason": "launch_grant_required",
                "launch_grant": "existing-profile",
                "permission_mode": mode.as_str(),
                "authorization_required": true,
                "authorization_host": self.approval_broker.provider_id(),
            })));
        };
        if request.profile.is_some() || request.allow_launch {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserConsentRequired,
                "strategy=existing_profile cannot be combined with profile or allow_launch",
            ));
        }

        let classification = self.platform.classify_browser(pid).await?;
        if !classification.supports_cdp || classification.engine != BrowserEngineFamily::Chromium {
            return Err(unsupported_engine_refusal(
                &classification,
                "attach_existing_profile",
            ));
        }
        self.native_window_checked(pid, window_id).await?;
        let automatic =
            super::existing_profile_setup_descriptor(classification.product_kind).is_some();
        if automatic {
            self.existing_profile_background_check(pid, request.foreground || guarded)?;
        }
        let fingerprint = self.platform.process_fingerprint(pid).await?;
        let mut setup = ExistingProfileSetupOutcome::default();
        let setup_request = ExistingProfileSetupRequest {
            pid,
            window_id,
            browser: classification.product_kind,
        };
        let mut pending_setup = None;
        let mut endpoint = self
            .platform
            .discover_existing_profile_endpoint(pid)
            .await?;
        if !automatic {
            // Discovery is read-only. Don't ask to bring a browser forward
            // for a consent prompt it cannot show without an endpoint.
            if endpoint.is_none() {
                let message = match classification.product_kind {
                    BrowserProduct::Helium => "Helium has no verified DevTools endpoint. Ask the \
                        user to enable remote debugging at helium://inspect/#remote-debugging in \
                        this instance, then retry. Otherwise use the native window."
                        .to_owned(),
                    product => format!(
                        "{product:?} has no verified DevTools endpoint. Enable remote debugging \
                         manually in this app before retrying, or use the native window."
                    ),
                };
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRequiresSetup,
                    message,
                ));
            }
            self.existing_profile_background_check(pid, request.foreground || guarded)?;
        }
        if endpoint.is_none() {
            setup = self
                .platform
                .setup_existing_profile_endpoint(setup_request.clone())
                .await?;
            pending_setup = Some(PendingExistingProfileSetup::new(
                self.platform.clone(),
                setup_request.clone(),
            ));

            // Setup is allowed to interact only with the already-approved
            // process/window generation. Re-prove both before accepting the
            // newly exposed listener.
            if let Err(error) = self.native_window_checked(pid, window_id).await {
                return Err(rollback_pending_setup(
                    pending_setup,
                    with_setup_side_effects(error, &setup),
                )
                .await);
            }
            let current_fingerprint = match self.platform.process_fingerprint(pid).await {
                Ok(fingerprint) => fingerprint,
                Err(error) => {
                    return Err(rollback_pending_setup(
                        pending_setup,
                        with_setup_side_effects(error, &setup),
                    )
                    .await)
                }
            };
            if current_fingerprint != fingerprint {
                let error = with_setup_side_effects(
                    BrowserRefusal::new(
                        BrowserRefusalCode::BrowserBindingStale,
                        "the approved browser process changed while remote debugging was being enabled",
                    ),
                    &setup,
                );
                return Err(rollback_pending_setup(pending_setup, error).await);
            }
            endpoint = setup.endpoint.clone();
            if endpoint.is_none() {
                endpoint = match self.platform.discover_existing_profile_endpoint(pid).await {
                    Ok(endpoint) => endpoint,
                    Err(error) => {
                        return Err(rollback_pending_setup(
                            pending_setup,
                            with_setup_side_effects(error, &setup),
                        )
                        .await)
                    }
                };
            }
        }
        let endpoint = match endpoint {
            Some(endpoint) => endpoint,
            None => {
                let error = with_setup_side_effects(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRequiresSetup,
                    "the approved browser still has no uniquely proven DevTools endpoint after bounded setup",
                ), &setup);
                return Err(rollback_pending_setup(pending_setup, error).await);
            }
        };
        if endpoint.ownership.owner_pid != pid {
            let error = with_setup_side_effects(
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                    "the existing-profile endpoint is not owned by the approved browser process",
                ),
                &setup,
            );
            return Err(rollback_pending_setup(pending_setup, error).await);
        }

        // Host authorization is requested only after the exact process,
        // native window, browser product, and endpoint owner have all been
        // proven. Bounded capability manifests, launch grants, and unrestricted mode
        // never enter this callback path.
        let protected_consent = if matches!(consent_path, ConsentPath::Protected) {
            let transport_session = request
                .transport_session
                .as_deref()
                .unwrap_or(request.session.as_str());
            let approval_request = self.approval_broker.request(
                mode,
                "browser_prepare.existing_profile",
                crate::authorization::RiskClass::R2,
                request.session.clone(),
                transport_session.to_owned(),
                serde_json::json!({
                    "pid": pid,
                    "window_id": window_id,
                    "process_fingerprint": fingerprint.clone(),
                    "browser_product": classification.product_kind,
                    "endpoint_owner_pid": endpoint.ownership.owner_pid,
                }),
                format!(
                    "Attach Cua Driver to {:?} window {} using its logged-in profile",
                    classification.product_kind, window_id
                ),
            );
            match self.approval_broker.approve(&approval_request).await {
                Ok(consent) => Some(consent),
                Err(error) => {
                    let error = BrowserRefusal::new(
                        BrowserRefusalCode::BrowserConsentRequired,
                        format!("existing-profile authorization was not granted: {error}"),
                    )
                    .with_detail(serde_json::json!({
                        "permission_mode": mode.as_str(),
                        "trusted_consent_required": true,
                        "provider": self.approval_broker.provider_id(),
                        "approval_request_id": approval_request.nonce,
                    }));
                    return Err(rollback_pending_setup(pending_setup, error).await);
                }
            }
        } else {
            None
        };

        let previous_grant = self
            .existing_profile_grant(&request.session, request.transport_session.as_deref(), pid)
            .await;
        let previous_grant = match previous_grant {
            Ok(grant) => grant,
            Err(error) => {
                if let Some(protected) = protected_consent.as_ref() {
                    self.approval_broker.revoke(protected).await;
                }
                let error = with_setup_side_effects(error, &setup);
                return Err(rollback_pending_setup(pending_setup, error).await);
            }
        };
        let previous_generation = previous_grant.as_ref().map_or(0, |grant| grant.generation);
        let cleanup_remote_debugging = setup.enabled_remote_debugging
            || previous_grant
                .as_ref()
                .is_some_and(|grant| grant.cleanup_remote_debugging);
        let grant = self.existing_profile_grants.mint(
            &request.session,
            request.transport_session.as_deref(),
            pid,
            window_id,
            fingerprint,
            "chromium".to_owned(),
            classification.product_kind,
            endpoint.ws_url.clone(),
            cleanup_remote_debugging,
            protected_consent,
        );
        // Minting parked an attached previous grant on its socket, so the new
        // generation joins it below without another browser prompt.
        if previous_grant.as_ref().is_some_and(|previous| {
            matches!(previous.attachment, super::grant::Attachment::Attached)
        }) {
            self.schedule_parked_reaper();
        }
        if let Some(previous) = previous_grant {
            if let Some(protected) = previous.protected_consent.as_ref() {
                self.approval_broker.revoke(protected).await;
            }
        }
        // A person can answer the prompt only when it opens where they can
        // see it. Under the background guard it opens on another Space.
        let person_wait = if guarded {
            Duration::ZERO
        } else {
            PERSON_CONSENT_BOUND
        };
        let (claimed, displayed_consent_prompt) = match claim_with_delayed_consent(
            claim_responsive_existing_profile_socket(
                &self.pool,
                &endpoint.ws_url,
                grant.generation,
            ),
            |action| {
                self.platform
                    .handle_existing_profile_consent(BrowserConsentRequest {
                        action,
                        pid,
                        window_id,
                        attempt: 1,
                    })
            },
            person_wait,
        )
        .await
        {
            Ok(result) => result,
            Err(error) => {
                // The helper owns and cancels the connection future before it
                // returns a consent error. Grant revocation can therefore take
                // the same socket-pool mutex without deadlocking.
                let error = self
                    .close_abandoned_consent_prompt(pid, window_id, error)
                    .await;
                self.revoke_existing_profile_grant(
                    &request.session,
                    request.transport_session.as_deref(),
                    pid,
                )
                .await;
                let error = with_setup_side_effects(error, &setup);
                return Err(rollback_pending_setup(pending_setup, error).await);
            }
        };
        // Chrome on Windows can reject the WebSocket handshake that was
        // pending while its native remote-debugging consent prompt was open.
        // After an explicit acceptance, make one fresh, bounded dial to the
        // same attested endpoint under the same grant. The driver does not
        // broaden the approved target. Because Chrome can require consent for
        // each genuinely new browser-level socket, the one fresh dial handles
        // one exact browser-owned prompt against the same PID and window.
        let retry = claim_with_delayed_consent(
            claim_responsive_existing_profile_socket(
                &self.pool,
                &endpoint.ws_url,
                grant.generation,
            ),
            |action| {
                self.platform
                    .handle_existing_profile_consent(BrowserConsentRequest {
                        action,
                        pid,
                        window_id,
                        attempt: 2,
                    })
            },
            person_wait,
        );
        let (claimed, initial_claim_error, fresh_consent_prompt) =
            match retry_claim_after_accepted_consent(claimed, displayed_consent_prompt, retry).await
            {
                Ok(result) => result,
                Err(error) => {
                    let error = self
                        .close_abandoned_consent_prompt(pid, window_id, error)
                        .await;
                    self.revoke_existing_profile_grant(
                        &request.session,
                        request.transport_session.as_deref(),
                        pid,
                    )
                    .await;
                    let error = with_prepare_side_effects(error, &setup, displayed_consent_prompt);
                    return Err(rollback_pending_setup(pending_setup, error).await);
                }
            };
        let displayed_consent_prompt = displayed_consent_prompt || fresh_consent_prompt;
        if let Err(final_claim_error) = claimed {
            self.revoke_existing_profile_grant(
                &request.session,
                request.transport_session.as_deref(),
                pid,
            )
            .await;
            // Chromium answers 403 when its prompt is cancelled, closed or
            // turned off, or when it has no window to show it in. Only a dial
            // the driver accepted no prompt for is read that way.
            let refusal = if initial_claim_error.is_none()
                && super::cdp_ws::handshake_refused(&final_claim_error)
            {
                BrowserRefusal::connection_declined()
            } else {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserReconnectExhausted,
                    "the approved browser socket could not be claimed",
                )
                .with_detail(serde_json::json!({
                    "retried_after_consent": initial_claim_error.is_some(),
                    "fresh_claim_failed": initial_claim_error.is_some(),
                }))
            };
            let error = with_prepare_side_effects(refusal, &setup, displayed_consent_prompt);
            return Err(rollback_pending_setup(pending_setup, error).await);
        }
        if let Some(pending_setup) = pending_setup {
            match pending_setup.commit().await {
                Ok(closed) => setup.closed_setup_page = closed,
                Err(error) => {
                    self.revoke_existing_profile_grant(
                        &request.session,
                        request.transport_session.as_deref(),
                        pid,
                    )
                    .await;
                    return Err(with_prepare_side_effects(
                        error,
                        &setup,
                        displayed_consent_prompt,
                    ));
                }
            }
        }
        self.store
            .invalidate_endpoint_generation(pid, previous_generation);

        Ok(PrepareOutcome {
            action: PrepareAction::AttachedExistingProfile,
            endpoint: Some(endpoint),
            message: "Attached to the approved existing Chromium profile. Bind the native window again before using browser capabilities.".to_owned(),
            prepared_pid: Some(pid),
            side_effects: PrepareSideEffects {
                displayed_consent_prompt,
                changed_preferences: setup.enabled_remote_debugging,
                opened_setup_page: setup.opened_setup_page,
                closed_setup_page: setup.closed_setup_page,
                enabled_remote_debugging: setup.enabled_remote_debugging,
                used_bounded_pixel_fallback: setup.used_bounded_pixel_fallback,
                focused_setup_address_field: setup.focused_setup_address_field,
                foregrounded_window: setup.foregrounded_window,
                injected_global_input: setup.injected_global_input,
                ..PrepareSideEffects::default()
            },
            attachment: Some(PrepareAttachment {
                kind: PrepareAttachmentKind::ExistingProfile,
                browser: "chromium".to_owned(),
                capabilities_invalidated: true,
                next_action: "get_browser_state".to_owned(),
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawned_attestation_retries_absence_but_propagates_profile_errors() {
        use super::super::types::EndpointTransport;
        use super::super::v2_tests::fixture;
        for case in ["missing", "wrong_url", "malformed", "unreadable"] {
            let f = fixture().await;
            let endpoint = OwnedEndpoint {
                ws_url: "ws://127.0.0.1:9222/devtools/browser/expected".into(),
                http_port: Some(9222),
                transport: EndpointTransport::DevToolsActivePort,
                ownership: EndpointOwnershipProof {
                    method: EndpointOwnershipMethod::DevtoolsActivePortsFile,
                    owner_pid: 1,
                    listener_pid: None,
                    detail: None,
                },
            };
            let first = match case {
                "missing" => Ok(None),
                "wrong_url" => {
                    let mut wrong = endpoint.clone();
                    wrong.ws_url.push_str("-host");
                    Ok(Some(wrong))
                }
                "malformed" => Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                    "malformed second read",
                )),
                _ => Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    "unreadable second read",
                )),
            };
            f.state.lock().unwrap().endpoint_responses = [first, Ok(Some(endpoint.clone()))].into();
            let result = attest_spawned_endpoint(&f.engine, 1, endpoint.clone()).await;
            if matches!(case, "missing" | "wrong_url") {
                assert_eq!(result.unwrap().ws_url, endpoint.ws_url);
                assert_eq!(f.state.lock().unwrap().endpoint_discovery_count, 2);
            } else {
                assert_eq!(
                    result.unwrap_err().code,
                    if case == "malformed" {
                        BrowserRefusalCode::BrowserEndpointOwnerMismatch
                    } else {
                        BrowserRefusalCode::BrowserRouteUnavailable
                    }
                );
                assert_eq!(f.state.lock().unwrap().endpoint_discovery_count, 1);
            }
        }
    }

    /// Adapt a one-shot consent closure: with a zero person wait the driver
    /// makes exactly one observation.
    fn once<C>(
        consent: impl FnOnce(BrowserConsentAction) -> C,
    ) -> impl FnMut(BrowserConsentAction) -> C {
        let mut consent = Some(consent);
        move |action| (consent.take().expect("exactly one observation"))(action)
    }

    struct DropSignal(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// The browser holds the handshake until its prompt is answered. When the
    /// driver could not answer it (prompt unreadable, ambiguous, or slower
    /// than the automatic bound), a person's later Allow must complete this
    /// same pending connection instead of a dropped one.
    #[tokio::test(start_paused = true)]
    async fn a_person_answer_completes_the_same_pending_claim_after_the_driver_gave_up() {
        for consent_error in [true, false] {
            let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let guard = DropSignal(dropped.clone());
            let mut claim = Box::pin(async move {
                let _guard = guard;
                // The person clicks Allow 30 s in, long after the 4 s bound.
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok::<_, anyhow::Error>(5_u8)
            });
            let consent = async move {
                if consent_error {
                    Err(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserWrongTargetRefused,
                        "no exact consent prompt was readable",
                    ))
                } else {
                    std::future::pending().await
                }
            };
            let (result, accepted) = claim_with_optional_consent(
                &mut claim,
                &BrowserConsentAction::default(),
                consent,
                PERSON_CONSENT_BOUND,
            )
            .await
            .expect("the person's answer must attach");
            assert_eq!(result.unwrap(), 5);
            assert!(accepted);
            drop(claim);
            assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_prompt_refuses_as_consent_required_not_wrong_target() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = DropSignal(dropped.clone());
        let mut claim = Box::pin(async move {
            let _guard = guard;
            std::future::pending::<anyhow::Result<u8>>().await
        });
        let error = claim_with_optional_consent(
            &mut claim,
            &BrowserConsentAction::default(),
            std::future::pending(),
            PERSON_CONSENT_BOUND,
        )
        .await
        .expect_err("nobody answered");
        assert_eq!(error.code, BrowserRefusalCode::BrowserConsentRequired);
        assert_eq!(
            error.detail.as_ref().unwrap()["reason"],
            "browser_consent_unanswered"
        );
        drop(claim);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));

        // Without a person who can see the prompt the attempt still ends at
        // the automatic bound, with the same honest code.
        let mut claim = Box::pin(std::future::pending::<anyhow::Result<u8>>());
        let started = tokio::time::Instant::now();
        let error = claim_with_optional_consent(
            &mut claim,
            &BrowserConsentAction::default(),
            std::future::pending(),
            Duration::ZERO,
        )
        .await
        .expect_err("background attempts do not wait for a person");
        assert_eq!(error.code, BrowserRefusalCode::BrowserConsentRequired);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_pending_connection_while_waiting_for_a_person_is_a_decline() {
        let mut claim = Box::pin(async {
            tokio::time::sleep(Duration::from_secs(9)).await;
            Err::<u8, _>(anyhow::anyhow!("handshake rejected"))
        });
        let error = claim_with_optional_consent(
            &mut claim,
            &BrowserConsentAction::default(),
            std::future::pending(),
            PERSON_CONSENT_BOUND,
        )
        .await
        .expect_err("a declined prompt must not attach");
        assert_eq!(error.code, BrowserRefusalCode::BrowserConsentRevoked);
        assert_eq!(
            error.detail.as_ref().unwrap()["reason"],
            "browser_consent_declined"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_that_renders_after_the_first_observation_is_still_answered() {
        let attempts = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let counted = attempts.clone();
        let (approved, waiting) = tokio::sync::oneshot::channel::<()>();
        let approved = Arc::new(Mutex::new(Some(approved)));
        let started = tokio::time::Instant::now();
        let (result, accepted) = claim_with_delayed_consent(
            async move {
                waiting.await.expect("the driver answers the late prompt");
                Ok::<_, anyhow::Error>(3_u8)
            },
            move |action| {
                let attempt = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let approved = approved.clone();
                async move {
                    if attempt < 3 {
                        // The prompt is not in the tree yet; this observation
                        // spends its whole bound looking for it.
                        tokio::time::sleep(AUTOMATIC_CONSENT_BOUND * 2).await;
                        return Err(BrowserRefusal::new(
                            BrowserRefusalCode::BrowserWrongTargetRefused,
                            "no exact consent prompt appeared",
                        ));
                    }
                    action.perform(|| approved.lock().unwrap().take().unwrap().send(()).unwrap());
                    Ok(BrowserConsentOutcome::Accepted)
                }
            },
            PERSON_CONSENT_BOUND,
        )
        .await
        .expect("a late prompt must still be answered by the driver");
        assert_eq!(result.unwrap(), 3);
        assert!(accepted);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(started.elapsed() < PERSON_CONSENT_BOUND);
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_that_never_renders_ends_at_the_person_bound_with_the_cause() {
        let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = attempts.clone();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = DropSignal(dropped.clone());
        let started = tokio::time::Instant::now();
        let error = claim_with_delayed_consent(
            async move {
                let _guard = guard;
                std::future::pending::<anyhow::Result<u8>>().await
            },
            move |_| {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // Fails at once, so the loop must pace itself.
                async {
                    Err::<BrowserConsentOutcome, _>(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserWrongTargetRefused,
                        "no exact consent prompt appeared",
                    ))
                }
            },
            PERSON_CONSENT_BOUND,
        )
        .await
        .expect_err("nobody answered");
        assert_eq!(error.code, BrowserRefusalCode::BrowserConsentRequired);
        let detail = error.detail.as_ref().unwrap();
        assert_eq!(detail["reason"], "browser_consent_unanswered");
        assert_eq!(
            detail["driver_cause"]["message"],
            "no exact consent prompt appeared"
        );
        assert!(started.elapsed() >= PERSON_CONSENT_BOUND);
        assert!(started.elapsed() < PERSON_CONSENT_BOUND + Duration::from_secs(2));
        let attempts = attempts.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            (2..=1000).contains(&attempts),
            "paced re-observation, not one attempt and not a hot loop: {attempts}"
        );
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_prompt_surface_and_a_failed_press_are_not_retried() {
        for started_press in [false, true] {
            let attempts = Arc::new(std::sync::atomic::AtomicU8::new(0));
            let counted = attempts.clone();
            let error = claim_with_delayed_consent(
                std::future::pending::<anyhow::Result<u8>>(),
                move |action| {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        if started_press {
                            action.perform(|| ());
                            Err(BrowserRefusal::new(
                                BrowserRefusalCode::BrowserWrongTargetRefused,
                                "the exact Allow action failed",
                            ))
                        } else {
                            Err(BrowserRefusal::new(
                                BrowserRefusalCode::BrowserRouteUnavailable,
                                "this platform cannot read the prompt",
                            ))
                        }
                    }
                },
                PERSON_CONSENT_BOUND,
            )
            .await
            .expect_err("must fail at once");
            assert_eq!(
                error.code,
                if started_press {
                    BrowserRefusalCode::BrowserWrongTargetRefused
                } else {
                    BrowserRefusalCode::BrowserRouteUnavailable
                }
            );
            assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_person_decline_after_the_driver_stopped_finding_a_prompt_is_a_decline() {
        let error = claim_with_delayed_consent(
            async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Err::<u8, _>(anyhow::anyhow!("handshake rejected"))
            },
            |_| async {
                Err::<BrowserConsentOutcome, _>(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "no exact consent prompt appeared",
                ))
            },
            PERSON_CONSENT_BOUND,
        )
        .await
        .expect_err("a declined prompt must not attach");
        assert_eq!(error.code, BrowserRefusalCode::BrowserConsentRevoked);
    }

    #[tokio::test]
    async fn claim_completion_preserves_started_consent_confirmation() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let confirmed = Arc::new(AtomicBool::new(false));
        let confirmation = confirmed.clone();
        let (action_tx, action_rx) = tokio::sync::oneshot::channel();
        let mut claim = Box::pin(async {
            action_rx.await.unwrap();
            Ok::<_, anyhow::Error>(7_u8)
        });
        let action = BrowserConsentAction::default();
        let marker = action.clone();
        let consent = async move {
            marker.perform(|| ());
            action_tx.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            confirmation.store(true, Ordering::SeqCst);
            Ok(BrowserConsentOutcome::Accepted)
        };
        let (result, displayed) =
            claim_with_optional_consent(&mut claim, &action, consent, Duration::ZERO)
                .await
                .unwrap();
        assert_eq!(result.unwrap(), 7);
        assert!(displayed, "performed consent must be reported");
        assert!(
            confirmed.load(Ordering::SeqCst),
            "post-action confirmation was cancelled"
        );
    }

    #[tokio::test]
    async fn started_consent_settles_success_refusal_and_timeout_for_both_claim_results() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for claim_succeeds in [true, false] {
            for outcome in 0..4 {
                let action = BrowserConsentAction::default();
                let marker = action.clone();
                let settled = Arc::new(AtomicBool::new(false));
                let settle_marker = settled.clone();
                let dropped = Arc::new(AtomicBool::new(false));
                let drop_signal = DropSignal(dropped.clone());
                let (tx, rx) = tokio::sync::oneshot::channel();
                let mut claim = Box::pin(async move {
                    rx.await.unwrap();
                    if claim_succeeds {
                        Ok(7_u8)
                    } else {
                        Err(anyhow::anyhow!("claim failed"))
                    }
                });
                let consent = async move {
                    let _drop_signal = drop_signal;
                    marker.perform(|| tx.send(()).unwrap());
                    if outcome >= 2 {
                        // Model Linux's non-cancellable native action worker.
                        tokio::task::spawn_blocking(|| {
                            std::thread::sleep(Duration::from_millis(4100));
                        })
                        .await
                        .unwrap();
                    } else {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    settle_marker.store(true, Ordering::SeqCst);
                    if outcome == 0 || outcome == 2 {
                        Ok(BrowserConsentOutcome::Accepted)
                    } else {
                        Err(BrowserRefusal::new(
                            BrowserRefusalCode::BrowserConsentRevoked,
                            "native action refused",
                        ))
                    }
                };
                let result =
                    claim_with_optional_consent(&mut claim, &action, consent, Duration::ZERO).await;
                assert!(dropped.load(Ordering::SeqCst));
                match outcome {
                    0 | 2 => {
                        let (claim, displayed) = result.unwrap();
                        assert_eq!(claim.is_ok(), claim_succeeds);
                        assert!(displayed && settled.load(Ordering::SeqCst));
                    }
                    1 | 3 => assert_eq!(
                        result.unwrap_err().code,
                        BrowserRefusalCode::BrowserConsentRevoked
                    ),
                    _ => unreachable!(),
                }
            }
        }
    }

    #[tokio::test]
    async fn late_confirmed_consent_allows_the_original_pending_claim_to_finish() {
        let action = BrowserConsentAction::default();
        let marker = action.clone();
        let (confirmed, awaiting_confirmation) = tokio::sync::oneshot::channel();
        let mut claim = Box::pin(async move {
            awaiting_confirmation.await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok::<_, anyhow::Error>(7_u8)
        });
        let consent = async move {
            marker.perform(|| ());
            tokio::time::sleep(Duration::from_millis(4100)).await;
            confirmed.send(()).unwrap();
            Ok(BrowserConsentOutcome::Accepted)
        };

        let (result, displayed) =
            claim_with_optional_consent(&mut claim, &action, consent, Duration::ZERO)
                .await
                .unwrap();
        assert_eq!(result.unwrap(), 7);
        assert!(displayed);
    }

    #[tokio::test]
    async fn timed_out_consent_drains_before_pending_claim_is_dropped() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let claim_dropped = Arc::new(AtomicBool::new(false));
        let claim_guard = DropSignal(claim_dropped.clone());
        let worker_done = Arc::new(AtomicBool::new(false));
        let finished = worker_done.clone();
        let dropped_during_worker = claim_dropped.clone();
        let result = claim_with_delayed_consent(
            async move {
                let _guard = claim_guard;
                std::future::pending::<anyhow::Result<u8>>().await
            },
            once(|action| async move {
                action
                    .perform(|| {
                        tokio::task::spawn_blocking(move || {
                            std::thread::sleep(Duration::from_millis(4100));
                            assert!(!dropped_during_worker.load(Ordering::SeqCst));
                            finished.store(true, Ordering::SeqCst);
                        })
                    })
                    .await
                    .unwrap();
                Ok(BrowserConsentOutcome::Accepted)
            }),
            Duration::ZERO,
        )
        .await;
        assert_eq!(
            result.unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
        assert!(
            worker_done.load(Ordering::SeqCst),
            "attempt returned before worker settlement"
        );
        assert!(
            claim_dropped.load(Ordering::SeqCst),
            "caller must be able to revoke without a pending claim"
        );
    }

    #[tokio::test]
    async fn idle_claim_failure_cancels_unused_consent_without_waiting() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signal = DropSignal(dropped.clone());
        let mut claim = Box::pin(async { Err::<u8, _>(anyhow::anyhow!("dial failed")) });
        let consent = async move {
            let _signal = signal;
            std::future::pending::<Result<BrowserConsentOutcome, BrowserRefusal>>().await
        };
        let (result, displayed) = tokio::time::timeout(
            Duration::from_millis(100),
            claim_with_optional_consent(
                &mut claim,
                &BrowserConsentAction::default(),
                consent,
                Duration::ZERO,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.unwrap_err().to_string(), "dial failed");
        assert!(!displayed);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn started_action_cannot_settle_as_not_present() {
        let action = BrowserConsentAction::default();
        let marker = action.clone();
        let mut claim = Box::pin(std::future::pending::<anyhow::Result<u8>>());
        let result = claim_with_optional_consent(
            &mut claim,
            &action,
            async move {
                marker.perform(|| ());
                Ok(BrowserConsentOutcome::NotPresent)
            },
            Duration::ZERO,
        )
        .await;
        assert_eq!(
            result.unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    #[tokio::test]
    async fn completed_claim_wins_while_optional_consent_is_absent() {
        let mut claim = Box::pin(async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok::<_, anyhow::Error>(7_u8)
        });
        let consent = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "no consent surface",
            ))
        };
        let (result, displayed) = claim_with_optional_consent(
            &mut claim,
            &BrowserConsentAction::default(),
            consent,
            Duration::ZERO,
        )
        .await
        .expect("the completed claim should win the race");
        assert_eq!(result.unwrap(), 7);
        assert!(!displayed);
    }

    #[tokio::test]
    async fn accepted_consent_waits_for_the_same_claim() {
        let mut claim = Box::pin(async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok::<_, anyhow::Error>(9_u8)
        });
        let (result, displayed) = claim_with_optional_consent(
            &mut claim,
            &BrowserConsentAction::default(),
            async { Ok(BrowserConsentOutcome::Accepted) },
            Duration::ZERO,
        )
        .await
        .expect("accepted consent should resume the existing claim");
        assert_eq!(result.unwrap(), 9);
        assert!(displayed);
    }

    #[tokio::test]
    async fn rejected_initial_claim_handles_consent_for_the_one_fresh_dial() {
        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (first_approved, first_waiting) = tokio::sync::oneshot::channel();
        let first_attempts = attempts.clone();
        let (initial, displayed) = claim_with_delayed_consent(
            async move {
                first_waiting.await.expect("first consent should complete");
                Err::<u8, _>(anyhow::anyhow!("first handshake rejected"))
            },
            once(|action| async move {
                assert!(!action.started());
                first_attempts.lock().unwrap().push(1_u8);
                action.perform(|| first_approved.send(()).unwrap());
                Ok(BrowserConsentOutcome::Accepted)
            }),
            Duration::ZERO,
        )
        .await
        .expect("first consent should remain bound to the initial claim");

        let (second_approved, second_waiting) = tokio::sync::oneshot::channel();
        let second_attempts = attempts.clone();
        let retry = claim_with_delayed_consent(
            async move {
                second_waiting
                    .await
                    .expect("second consent should complete");
                Ok::<_, anyhow::Error>(11_u8)
            },
            once(|action| async move {
                assert!(!action.started());
                second_attempts.lock().unwrap().push(2_u8);
                action.perform(|| second_approved.send(()).unwrap());
                Ok(BrowserConsentOutcome::Accepted)
            }),
            Duration::ZERO,
        );
        let (result, initial_error, fresh_displayed) =
            retry_claim_after_accepted_consent(initial, displayed, retry)
                .await
                .expect("the bounded fresh claim should handle its own consent");

        assert_eq!(result.unwrap(), 11);
        assert_eq!(
            initial_error.expect("initial error").to_string(),
            "first handshake rejected"
        );
        assert!(fresh_displayed);
        assert_eq!(*attempts.lock().unwrap(), vec![1, 2]);
    }

    #[tokio::test]
    async fn immediately_completed_fresh_claim_does_not_poll_second_consent() {
        let consent_polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let consent_marker = consent_polled.clone();
        let retry = claim_with_delayed_consent(
            async { Ok::<_, anyhow::Error>(17_u8) },
            once(|_| async move {
                consent_marker.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(BrowserConsentOutcome::Accepted)
            }),
            Duration::ZERO,
        );
        let (result, initial_error, fresh_displayed) = retry_claim_after_accepted_consent(
            Err(anyhow::anyhow!("first handshake rejected")),
            true,
            retry,
        )
        .await
        .expect("the immediate fresh claim should win before consent");

        assert_eq!(result.unwrap(), 17);
        assert!(initial_error.is_some());
        assert!(!fresh_displayed);
        assert!(!consent_polled.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn rejected_second_consent_cancels_the_fresh_claim_before_returning() {
        let claim_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drop_signal = DropSignal(claim_dropped.clone());
        let retry = claim_with_delayed_consent(
            async move {
                let _drop_signal = drop_signal;
                std::future::pending::<anyhow::Result<u8>>().await
            },
            once(|action| async move {
                action.perform(|| ());
                Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserConsentRevoked,
                    "second consent was revoked",
                ))
            }),
            Duration::ZERO,
        );
        let error = retry_claim_after_accepted_consent(
            Err(anyhow::anyhow!("first handshake rejected")),
            true,
            retry,
        )
        .await
        .expect_err("the second consent refusal must fail closed");

        assert_eq!(error.code, BrowserRefusalCode::BrowserConsentRevoked);
        assert!(claim_dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn accepted_consent_retries_one_failed_claim_with_a_fresh_dial() {
        let (result, initial_error, fresh_displayed) = retry_claim_after_accepted_consent(
            Err(anyhow::anyhow!("pre-consent handshake rejected")),
            true,
            async { Ok((Ok::<_, anyhow::Error>(11_u8), false)) },
        )
        .await
        .expect("the fresh claim should succeed");
        assert_eq!(result.unwrap(), 11);
        assert_eq!(
            initial_error.expect("initial error").to_string(),
            "pre-consent handshake rejected"
        );
        assert!(!fresh_displayed);
    }

    #[tokio::test]
    async fn claim_failure_without_accepted_consent_is_not_retried() {
        let retry_polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let retry_marker = retry_polled.clone();
        let (result, initial_error, fresh_displayed) = retry_claim_after_accepted_consent(
            Err::<u8, _>(anyhow::anyhow!("connection refused")),
            false,
            async move {
                retry_marker.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok((Ok::<_, anyhow::Error>(12_u8), false))
            },
        )
        .await
        .expect("a claim without accepted consent should not retry");
        assert_eq!(result.unwrap_err().to_string(), "connection refused");
        assert!(initial_error.is_none());
        assert!(!fresh_displayed);
        assert!(!retry_polled.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn successful_claim_does_not_retry_after_accepted_consent() {
        let retry_polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let retry_marker = retry_polled.clone();
        let (result, initial_error, fresh_displayed) =
            retry_claim_after_accepted_consent(Ok::<_, anyhow::Error>(13_u8), true, async move {
                retry_marker.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok((Ok::<_, anyhow::Error>(14_u8), false))
            })
            .await
            .expect("a successful claim should not retry");
        assert_eq!(result.unwrap(), 13);
        assert!(initial_error.is_none());
        assert!(!fresh_displayed);
        assert!(!retry_polled.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn accepted_consent_limits_a_failed_fresh_dial_to_one_retry() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempt_counter = attempts.clone();
        let (result, initial_error, fresh_displayed) = retry_claim_after_accepted_consent(
            Err::<u8, _>(anyhow::anyhow!("pre-consent handshake rejected")),
            true,
            async move {
                attempt_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok((
                    Err::<u8, _>(anyhow::anyhow!("fresh handshake rejected")),
                    true,
                ))
            },
        )
        .await
        .expect("the bounded fresh claim should return its connection result");
        assert_eq!(result.unwrap_err().to_string(), "fresh handshake rejected");
        assert_eq!(
            initial_error.expect("initial error").to_string(),
            "pre-consent handshake rejected"
        );
        assert!(fresh_displayed);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn setup_side_effects_are_preserved_on_refusal() {
        let error = with_setup_side_effects(
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserBindingStale,
                "fixture binding changed",
            )
            .with_detail(serde_json::json!({"original": true})),
            &ExistingProfileSetupOutcome {
                opened_setup_page: true,
                closed_setup_page: true,
                enabled_remote_debugging: true,
                used_bounded_pixel_fallback: true,
                focused_setup_address_field: true,
                foregrounded_window: true,
                injected_global_input: true,
                endpoint: None,
            },
        );
        let detail = error.detail.expect("setup detail");
        assert_eq!(detail["setup_side_effects"]["opened_setup_page"], true);
        assert_eq!(
            detail["setup_side_effects"]["enabled_remote_debugging"],
            true
        );
        assert_eq!(
            detail["setup_side_effects"]["used_bounded_pixel_fallback"],
            true
        );
        assert_eq!(detail["cause"]["original"], true);
    }

    #[test]
    fn profile_marker_must_match_mode_and_name_exactly() {
        let path = std::env::temp_dir().join(format!(
            "cua-driver-profile-marker-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir(&path).unwrap();
        let expected = ProfileMarker {
            schema: PROFILE_SCHEMA.to_owned(),
            mode: PrepareProfileMode::IsolatedNamed,
            name: Some("research".to_owned()),
        };
        write_profile_marker(&path, &expected).unwrap();
        assert!(profile_matches_marker(&path, &expected));
        assert!(!profile_matches_marker(
            &path,
            &ProfileMarker {
                name: Some("other".to_owned()),
                ..expected.clone()
            }
        ));
        assert!(!profile_matches_marker(
            &path,
            &ProfileMarker {
                mode: PrepareProfileMode::IsolatedNew,
                name: None,
                ..expected.clone()
            }
        ));
        assert!(write_profile_marker(&path, &expected).is_err());
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn isolated_launch_uses_a_deterministic_clean_profile() {
        let profile = Path::new("profile-under-test");
        let command = isolated_browser_command("chromium-under-test", profile, false);
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        for required in [
            "--remote-debugging-port=0",
            "--user-data-dir=profile-under-test",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-default-apps",
            "--disable-extensions",
            "about:blank",
        ] {
            assert!(args.iter().any(|arg| arg == required), "missing {required}");
        }
        #[cfg(target_os = "windows")]
        for required in ["--window-position=40,40", "--window-size=900,640"] {
            assert!(args.iter().any(|arg| arg == required), "missing {required}");
        }
        #[cfg(target_os = "linux")]
        assert!(args.iter().any(|arg| arg == "--password-store=basic"));
        // macOS: a driver-owned profile never touches the login keychain, so
        // launching it can never raise a Keychain prompt.
        assert_eq!(
            args.iter().any(|arg| arg == MACOS_MOCK_KEYCHAIN_SWITCH),
            cfg!(target_os = "macos")
        );
    }

    fn temp_profile_root(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("cua-launch-guard-{label}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn command_args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn only_driver_owned_profiles_get_a_launch_command() {
        let root = temp_profile_root("owned");
        let marker = ProfileMarker {
            schema: PROFILE_SCHEMA.to_owned(),
            mode: PrepareProfileMode::IsolatedNew,
            name: None,
        };
        let owned = root.join("isolated-owned");
        fs::create_dir(&owned).unwrap();
        write_profile_marker(&owned, &marker).unwrap();
        let profile = |path: &Path| PreparedProfile {
            path: path.to_path_buf(),
            created: true,
            delete_on_cleanup: false,
            marker: marker.clone(),
        };

        let command =
            driver_owned_browser_command("chromium-under-test", &root, &profile(&owned), false)
                .expect("a marked profile under the root launches");
        let args = command_args(&command);
        assert!(args.contains(&format!("--user-data-dir={}", owned.display())));
        assert_eq!(
            args.iter().any(|arg| arg == MACOS_MOCK_KEYCHAIN_SWITCH),
            cfg!(target_os = "macos")
        );

        // A directory without the ownership marker, such as the user's own
        // browser profile, is never launched (with or without a mock keychain).
        let unmarked = root.join("Default");
        fs::create_dir(&unmarked).unwrap();
        // A marked directory outside the driver's root is not driver-owned either.
        let elsewhere = temp_profile_root("elsewhere");
        let outside = elsewhere.join("isolated-outside");
        fs::create_dir(&outside).unwrap();
        write_profile_marker(&outside, &marker).unwrap();
        for refused in [&unmarked, &outside, &root.join("missing")] {
            let error = driver_owned_browser_command(
                "chromium-under-test",
                &root,
                &profile(refused),
                false,
            )
            .expect_err("not a driver-owned profile");
            assert_eq!(error.code, BrowserRefusalCode::BrowserRouteUnavailable);
            assert!(
                error.message.contains("existing_profile"),
                "{}",
                error.message
            );
        }
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(elsewhere).unwrap();
    }

    #[test]
    fn the_launch_breaker_backs_off_after_repeated_failures() {
        let breaker = IsolatedLaunchBreaker::default();
        let start = Instant::now();
        for _ in 1..LAUNCH_FAILURES_BEFORE_BACKOFF {
            breaker
                .admit(start)
                .expect("early failures may retry at once");
            breaker.record_failure(start, LaunchFailure::Browser, "exited before DevTools");
        }
        breaker.admit(start).unwrap();
        breaker.record_failure(start, LaunchFailure::Browser, "exited before DevTools");

        let refusal = breaker.admit(start).expect_err("breaker is open");
        assert_eq!(refusal.code, BrowserRefusalCode::BrowserRouteUnavailable);
        let detail = refusal.detail.unwrap();
        assert_eq!(detail["reason"], "isolated_launch_backoff");
        assert_eq!(
            detail["consecutive_failures"],
            LAUNCH_FAILURES_BEFORE_BACKOFF
        );
        assert_eq!(
            detail["retry_after_seconds"],
            LAUNCH_FIRST_BACKOFF.as_secs()
        );
        assert_eq!(detail["last_failure"], "exited before DevTools");
        assert!(refusal.message.contains("exited before DevTools"));

        // After the back-off one attempt goes through; failing again doubles it.
        let later = start + LAUNCH_FIRST_BACKOFF;
        breaker.admit(later).expect("half-open after the back-off");
        breaker.record_failure(later, LaunchFailure::Browser, "timeout");
        assert!(breaker.admit(later + LAUNCH_FIRST_BACKOFF).is_err());
        assert!(breaker.admit(later + LAUNCH_FIRST_BACKOFF * 2).is_ok());

        // A success closes it again.
        breaker.record_success();
        breaker.admit(later).unwrap();
        breaker.record_failure(later, LaunchFailure::Browser, "timeout");
        assert!(breaker.admit(later).is_ok());
    }

    #[test]
    fn a_security_prompt_opens_the_launch_breaker_at_once() {
        let breaker = IsolatedLaunchBreaker::default();
        let now = Instant::now();
        breaker.record_failure(now, LaunchFailure::SecurityPrompt, "keychain prompt");
        assert!(breaker.admit(now).is_err());
        assert!(breaker.admit(now + LAUNCH_FIRST_BACKOFF).is_ok());
    }

    #[test]
    fn launch_backoff_doubles_up_to_its_cap() {
        assert_eq!(
            launch_backoff(LAUNCH_FAILURES_BEFORE_BACKOFF),
            LAUNCH_FIRST_BACKOFF
        );
        assert_eq!(
            launch_backoff(LAUNCH_FAILURES_BEFORE_BACKOFF + 1),
            LAUNCH_FIRST_BACKOFF * 2
        );
        assert_eq!(
            launch_backoff(LAUNCH_FAILURES_BEFORE_BACKOFF + 40),
            LAUNCH_MAX_BACKOFF
        );
        assert_eq!(launch_backoff(u32::MAX), LAUNCH_MAX_BACKOFF);
    }

    #[test]
    fn security_prompt_refusals_say_what_happened_and_never_answer() {
        for (already_open, reason) in [
            (true, SECURITY_PROMPT_REASON_OPEN),
            (false, SECURITY_PROMPT_REASON_APPEARED),
        ] {
            let refusal = security_prompt_refusal(already_open);
            assert_eq!(refusal.detail.unwrap()["reason"], reason);
        }
    }

    #[test]
    fn clean_launcher_exit_is_only_deferred_on_windows() {
        let mut command = if cfg!(target_os = "windows") {
            let mut command = Command::new("cmd.exe");
            command.args(["/C", "exit", "0"]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "exit 0"]);
            command
        };
        let status = command.status().unwrap();
        assert_eq!(
            clean_spawn_exit_can_be_launcher_handoff(&status),
            cfg!(target_os = "windows")
        );
    }

    #[test]
    fn spawned_runtime_promotes_a_proven_listener_without_losing_the_root() {
        let proof = EndpointOwnershipProof {
            method: EndpointOwnershipMethod::ListeningSocketPid,
            owner_pid: 42,
            listener_pid: Some(43),
            detail: Some("listener 43 proven inside process tree 42".to_owned()),
        };
        assert_eq!(spawned_runtime_pid(&proof), 43);
        assert_eq!(proof.owner_pid, 42);

        let root_owned = EndpointOwnershipProof {
            listener_pid: None,
            ..proof
        };
        assert_eq!(spawned_runtime_pid(&root_owned), 42);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn isolated_launch_can_select_native_wayland_and_test_vm_sandbox_mode() {
        let mut command = Command::new("chromium-under-test");
        configure_linux_isolated_browser_command(&mut command, true, LinuxBrowserSandbox::None);
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(args.iter().any(|arg| arg == "--password-store=basic"));
        assert!(args.iter().any(|arg| arg == "--ozone-platform=wayland"));
        assert!(args.iter().any(|arg| arg == "--no-sandbox"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn isolated_launch_sandbox_flags_follow_the_image_variables() {
        let flags = |vars: &[(&str, &str)]| {
            let vars = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<std::collections::HashMap<_, _>>();
            let sandbox = linux_browser_sandbox(|name| vars.get(name).cloned());
            let mut command = Command::new("chromium-under-test");
            configure_linux_isolated_browser_command(&mut command, false, sandbox);
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .filter(|arg| arg.contains("sandbox"))
                .collect::<Vec<_>>()
        };
        assert!(flags(&[]).is_empty());
        assert_eq!(
            flags(&[("CUA_DRIVER_BROWSER_NO_SECCOMP_SANDBOX", "1")]),
            ["--disable-seccomp-filter-sandbox"]
        );
        assert_eq!(
            flags(&[("CUA_DRIVER_BROWSER_NO_SANDBOX", "1")]),
            ["--no-sandbox"]
        );
        assert_eq!(
            flags(&[("CUA_E2E_BROWSER_NO_SANDBOX", "1")]),
            ["--no-sandbox"]
        );
        // --no-sandbox already drops the seccomp layer with the rest.
        assert_eq!(
            flags(&[
                ("CUA_DRIVER_BROWSER_NO_SANDBOX", "1"),
                ("CUA_DRIVER_BROWSER_NO_SECCOMP_SANDBOX", "1"),
            ]),
            ["--no-sandbox"]
        );
        assert!(flags(&[("CUA_DRIVER_BROWSER_NO_SECCOMP_SANDBOX", "0")]).is_empty());
    }

    #[test]
    fn resolve_isolated_launch_foreground_enforces_restore_and_reporting_contract() {
        let mut restores = Vec::new();
        let default_fg = IsolatedLaunchForeground::default();

        // 1. Prior foreground preserved -> both flags false, no restore.
        assert_eq!(
            resolve_isolated_launch_foreground(
                Some(99),
                Some(99),
                500,
                Some(500),
                default_fg,
                false,
                |p, b| {
                    restores.push((p, b));
                    true
                }
            ),
            (false, false)
        );
        assert!(restores.is_empty());

        // 2. Browser steals foreground, restore succeeds -> (true, true).
        assert_eq!(
            resolve_isolated_launch_foreground(
                Some(99),
                Some(500),
                500,
                Some(500),
                default_fg,
                false,
                |p, b| {
                    restores.push((p, b));
                    true
                }
            ),
            (true, true)
        );
        assert_eq!(restores, vec![(99, 500)]);
        restores.clear();

        // 3. Browser steals foreground, platform guard already restored it -> (true, true), no extra restore.
        let guard_restored = IsolatedLaunchForeground {
            came_forward: true,
            restored_frontmost: true,
            may_restore: true,
        };
        assert_eq!(
            resolve_isolated_launch_foreground(
                Some(99),
                Some(99),
                500,
                Some(500),
                guard_restored,
                false,
                |p, b| {
                    restores.push((p, b));
                    true
                }
            ),
            (true, true)
        );
        assert!(restores.is_empty());

        // 4. Guard restored earlier, then browser popped back and final restore fails -> (true, false).
        assert_eq!(
            resolve_isolated_launch_foreground(
                Some(99),
                Some(500),
                500,
                Some(500),
                guard_restored,
                false,
                |p, b| {
                    restores.push((p, b));
                    false
                }
            ),
            (true, false)
        );
        assert_eq!(restores, vec![(99, 500)]);
        restores.clear();

        // 5. Browser steals foreground, restore fails -> (true, false).
        assert_eq!(
            resolve_isolated_launch_foreground(
                Some(99),
                Some(500),
                500,
                Some(500),
                default_fg,
                true,
                |p, b| {
                    restores.push((p, b));
                    false
                }
            ),
            (true, false)
        );
        assert_eq!(restores, vec![(99, 500)]);
        restores.clear();

        // 6. User switches to a third app without browser ever stealing -> (false, false), no restore.
        assert_eq!(
            resolve_isolated_launch_foreground(
                Some(99),
                Some(77),
                500,
                Some(500),
                default_fg,
                false,
                |p, b| {
                    restores.push((p, b));
                    true
                }
            ),
            (false, false)
        );
        assert!(restores.is_empty());

        // 7. Browser briefly stole, then user switched to a third app -> (true, false), no restore.
        assert_eq!(
            resolve_isolated_launch_foreground(
                Some(99),
                Some(77),
                500,
                Some(500),
                default_fg,
                true,
                |p, b| {
                    restores.push((p, b));
                    true
                }
            ),
            (true, false)
        );
        assert!(restores.is_empty());

        // 8. Guard stood down (user or driver activated browser) -> (true, false), no restore.
        let stood_down = IsolatedLaunchForeground {
            came_forward: true,
            restored_frontmost: false,
            may_restore: false,
        };
        assert_eq!(
            resolve_isolated_launch_foreground(
                Some(99),
                Some(500),
                500,
                Some(500),
                stood_down,
                false,
                |p, b| {
                    restores.push((p, b));
                    true
                }
            ),
            (true, false)
        );
        assert!(restores.is_empty());

        // 9. Launcher-stub handoff: promoted runtime_pid in front is restored.
        assert_eq!(
            resolve_isolated_launch_foreground(
                Some(99),
                Some(501),
                500,
                Some(501),
                default_fg,
                false,
                |p, b| {
                    restores.push((p, b));
                    true
                }
            ),
            (true, true)
        );
        assert_eq!(restores, vec![(99, 501)]);
        restores.clear();

        // 10. No prior frontmost app -> steal reported without calling restore.
        assert_eq!(
            resolve_isolated_launch_foreground(
                None,
                Some(500),
                500,
                Some(500),
                default_fg,
                false,
                |p, b| {
                    restores.push((p, b));
                    true
                }
            ),
            (true, false)
        );
        assert!(restores.is_empty());
    }

    struct StubIsolatedProcess {
        pid: u32,
        killed: Arc<std::sync::atomic::AtomicBool>,
        waited: Arc<std::sync::atomic::AtomicBool>,
    }

    impl IsolatedBrowserProcess for StubIsolatedProcess {
        fn id(&self) -> u32 {
            self.pid
        }

        fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
            Ok(None)
        }

        fn kill(&mut self) -> std::io::Result<()> {
            self.killed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn wait(&mut self) -> std::io::Result<ExitStatus> {
            self.waited.store(true, std::sync::atomic::Ordering::SeqCst);
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "stub process cannot return ExitStatus",
            ))
        }
    }

    fn stub_managed_browser(
        pid: u32,
        endpoint_ws_url: Option<String>,
        session: &str,
    ) -> (
        ManagedBrowser,
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let browser = ManagedBrowser {
            child: Box::new(StubIsolatedProcess {
                pid,
                killed: killed.clone(),
                waited: waited.clone(),
            }),
            owned_pid: i64::from(pid),
            fingerprint: None,
            endpoint_ws_url,
            profile: PathBuf::new(),
            delete_profile: false,
            marker: ProfileMarker {
                schema: PROFILE_SCHEMA.to_owned(),
                mode: PrepareProfileMode::IsolatedNew,
                name: None,
            },
            owner_sessions: vec![session.to_owned()],
        };
        (browser, killed, waited)
    }

    #[cfg(unix)]
    struct KillOnDrop(i32);

    #[cfg(unix)]
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if self.0 > 1 {
                // SAFETY: test-owned grandchild PID validated > 1.
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                }
            }
        }
    }

    #[cfg(unix)]
    fn pid_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only probes existence of `pid`.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[cfg(unix)]
    fn wait_pid_gone(pid: i32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !pid_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[cfg(unix)]
    fn spawn_group_leader_with_grandchild(script: &str) -> (std::process::Child, KillOnDrop) {
        use std::io::BufRead as _;
        use std::os::unix::process::CommandExt as _;

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = command.spawn().expect("spawn sh");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("piped stdout"))
            .read_line(&mut line)
            .expect("read grandchild pid");
        let grandchild: i32 = line.trim().parse().expect("parse grandchild pid");
        (child, KillOnDrop(grandchild))
    }

    #[cfg(unix)]
    #[test]
    fn terminate_process_group_rejects_invalid_and_already_reaped_pids() {
        for invalid in [0_u32, 1, (i32::MAX as u32) + 1, u32::MAX] {
            assert!(
                !terminate_process_group(invalid, Duration::from_millis(50)),
                "pid {invalid} must never be signalled as a process group"
            );
            let (browser, killed, waited) = stub_managed_browser(invalid, None, "invalid-pid");
            drop(browser);
            assert!(killed.load(std::sync::atomic::Ordering::SeqCst));
            assert!(waited.load(std::sync::atomic::Ordering::SeqCst));
        }

        // Reap the leader directly while its grandchild remains in the old
        // process group: `terminate_process_group` must refuse to signal the
        // PGID once `waitid` can no longer confirm an unreaped leader.
        let (mut child, grandchild) = spawn_group_leader_with_grandchild("sleep 60 & echo $!");
        let leader_pid = child.id();
        assert!(child.wait().expect("reap leader").success());
        assert!(pid_alive(grandchild.0));
        assert!(
            !terminate_process_group(leader_pid, Duration::from_millis(50)),
            "already-reaped leader pid {leader_pid} must not be signalled"
        );
        assert!(
            pid_alive(grandchild.0),
            "grandchild in reaped leader's PGID must not be killed after reaping"
        );
        let grandchild_pid = grandchild.0;
        drop(grandchild);
        assert!(wait_pid_gone(grandchild_pid));
    }

    #[cfg(unix)]
    #[test]
    fn managed_browser_drop_kills_process_group_including_sigterm_ignoring_descendant() {
        let (child, grandchild) = spawn_group_leader_with_grandchild(
            "trap '' TERM; (trap '' TERM; exec sleep 60) & echo $!; wait",
        );
        let leader = child.id() as i32;
        assert!(pid_alive(grandchild.0));
        let browser = ManagedBrowser {
            child: Box::new(child),
            owned_pid: i64::from(leader),
            fingerprint: None,
            endpoint_ws_url: None,
            profile: PathBuf::new(),
            delete_profile: false,
            marker: ProfileMarker {
                schema: PROFILE_SCHEMA.to_owned(),
                mode: PrepareProfileMode::IsolatedNew,
                name: None,
            },
            owner_sessions: vec!["drop-sigterm-ignore".to_owned()],
        };
        drop(browser);
        assert!(wait_pid_gone(leader), "leader {leader} outlived drop");
        assert!(
            wait_pid_gone(grandchild.0),
            "grandchild {} outlived SIGTERM->SIGKILL escalation",
            grandchild.0
        );
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_created_profile_as_browser_kills_process_group_and_removes_profile() {
        let root = temp_profile_root("failed-launch");
        let path = root.join("isolated-failed");
        fs::create_dir(&path).unwrap();
        let marker = ProfileMarker {
            schema: PROFILE_SCHEMA.to_owned(),
            mode: PrepareProfileMode::IsolatedNew,
            name: None,
        };
        write_profile_marker(&path, &marker).unwrap();
        let profile = PreparedProfile {
            path: path.clone(),
            created: true,
            delete_on_cleanup: true,
            marker,
        };
        let (mut child, grandchild) =
            spawn_group_leader_with_grandchild("sleep 60 & echo $!; wait");
        let leader = child.id() as i32;
        assert!(pid_alive(grandchild.0));

        cleanup_created_profile_as_browser(&mut child, &profile);

        assert!(wait_pid_gone(leader), "leader {leader} outlived cleanup");
        assert!(
            wait_pid_gone(grandchild.0),
            "grandchild {} leaked on failed-launch cleanup",
            grandchild.0
        );
        assert!(!path.exists(), "driver-owned profile must be removed");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn try_wait_isolated_browser_kills_process_group_before_reaping_exited_leader() {
        let (mut child, grandchild) = spawn_group_leader_with_grandchild("sleep 60 & echo $!");
        let leader_pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = try_wait_isolated_browser(&mut child).expect("try_wait") {
                break status;
            }
            assert!(Instant::now() < deadline, "leader never exited");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success());
        assert!(
            wait_pid_gone(grandchild.0),
            "grandchild {} outlived early leader exit",
            grandchild.0
        );
        assert!(
            !terminate_process_group(leader_pid, Duration::from_millis(50)),
            "reaped leader must not be signalled on subsequent cleanup"
        );
    }

    async fn accept_once_and_signal_close() -> (
        String,
        tokio::sync::oneshot::Receiver<()>,
        tokio::task::JoinHandle<()>,
    ) {
        use futures_util::StreamExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            while let Some(Ok(_)) = ws.next().await {}
            let _ = closed_tx.send(());
        });
        (
            format!("ws://127.0.0.1:{port}/devtools/browser/isolated"),
            closed_rx,
            task,
        )
    }

    #[tokio::test]
    async fn cleanup_prepared_session_evicts_and_closes_reaped_browser_socket() {
        let f = super::super::v2_tests::fixture().await;
        let (url_reaped, closed_reaped, server_reaped) = accept_once_and_signal_close().await;
        let (url_kept, _closed_kept, server_kept) = accept_once_and_signal_close().await;
        let (url_contended, closed_contended, server_contended) =
            accept_once_and_signal_close().await;

        let conn_reaped = f.engine.pool.get(&url_reaped).await.unwrap();
        let conn_kept = f.engine.pool.get(&url_kept).await.unwrap();
        let conn_contended = f.engine.pool.get(&url_contended).await.unwrap();
        let weak_reaped = Arc::downgrade(&conn_reaped);
        let weak_contended = Arc::downgrade(&conn_contended);

        let session_reaped = format!("cleanup-evict-reaped-{}", uuid::Uuid::new_v4());
        let session_kept = format!("cleanup-evict-kept-{}", uuid::Uuid::new_v4());
        let session_contended = format!("cleanup-evict-contended-{}", uuid::Uuid::new_v4());
        let (browser_reaped, _, waited_reaped) =
            stub_managed_browser(0, Some(url_reaped.clone()), &session_reaped);
        let (browser_kept, _, _) = stub_managed_browser(0, Some(url_kept.clone()), &session_kept);
        let (browser_contended, _, _) =
            stub_managed_browser(0, Some(url_contended.clone()), &session_contended);
        {
            let mut browsers = f.engine.managed_browsers.lock().unwrap();
            browsers.push(browser_reaped);
            browsers.push(browser_kept);
            browsers.push(browser_contended);
        }

        drop(conn_reaped);
        f.engine.cleanup_prepared_session(&session_reaped);
        assert!(waited_reaped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            weak_reaped.upgrade().is_none(),
            "reaped browser connection must be evicted from CdpPool immediately"
        );
        tokio::time::timeout(Duration::from_secs(2), closed_reaped)
            .await
            .expect("peer must observe evicted socket closing")
            .expect("server close signal");

        let still_kept = f.engine.pool.get(&url_kept).await.unwrap();
        assert!(Arc::ptr_eq(&conn_kept, &still_kept));
        assert!(!still_kept.is_closed());

        drop(conn_contended);
        let lock = f.engine.pool.lock_for_test().await;
        f.engine.cleanup_prepared_session(&session_contended);
        assert!(
            weak_contended.upgrade().is_some(),
            "contended cleanup must not block waiting on the pool mutex"
        );
        drop(lock);
        tokio::time::timeout(Duration::from_secs(2), async {
            while weak_contended.upgrade().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("contended cleanup must evict asynchronously once the pool lock drops");
        tokio::time::timeout(Duration::from_secs(2), closed_contended)
            .await
            .expect("peer must observe asynchronously evicted socket closing")
            .expect("server close signal");

        f.engine.cleanup_prepared_session(&session_kept);
        server_reaped.abort();
        server_kept.abort();
        server_contended.abort();
    }
}
