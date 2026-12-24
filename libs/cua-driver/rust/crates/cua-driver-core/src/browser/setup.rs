// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One approved setup owns the exact native tab it opened through the
//! endpoint claim. No lookup by a reused window id is needed at cleanup.

use super::{
    existing_profile_setup_descriptor,
    profile::{active_port, probe_listeners, NativeProfile},
    BrowserRefusal, BrowserRefusalCode, BrowserSetupDescriptor, ExistingProfileSetupOutcome,
    ExistingProfileSetupRequest, OwnedEndpoint,
};
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

pub trait SetupUi: Send + 'static {
    fn commit(self: Box<Self>) -> Result<Option<bool>, BrowserRefusal>;
    fn rollback(self: Box<Self>, error: BrowserRefusal, consent_possible: bool) -> BrowserRefusal;
}

/// A setup tab closed by keyboard must still be the active setup page at
/// the moment of closing. AX uses a retained close button or native tab ID.
pub trait TemporaryTab: Sized + Send + 'static {
    fn effects(&self) -> &ExistingProfileSetupOutcome;
    fn rollback_remote_debugging(&mut self) -> bool;
    fn setup_page_active(&self) -> bool;
    fn close_tab(&mut self) -> anyhow::Result<()>;
    fn input_may_be_unread(&self) -> Option<bool> {
        None
    }

    fn close(&mut self) -> Result<Option<bool>, BrowserRefusal> {
        if !self.effects().opened_setup_page {
            return Ok(None);
        }
        // After unconfirmed input even a second shortcut can compound a
        // late key event. Do not retry it during rollback.
        if self.input_may_be_unread() == Some(true) || !self.setup_page_active() {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the temporary setup page was no longer exact before cleanup",
            ));
        }
        self.close_tab().map_err(|error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!("could not close the exact temporary setup tab: {error}"),
            )
        })?;
        Ok(Some(true))
    }

    fn abort(mut self, error: BrowserRefusal) -> BrowserRefusal {
        let mut details = self.effects().tab_effects();
        let restored = self.rollback_remote_debugging();
        details["closed_setup_page"] = self.close().ok().flatten().unwrap_or(false).into();
        if let Some(unread) = self.input_may_be_unread() {
            details["input_may_be_unread"] = unread.into();
        }
        cleanup_error(error, restored, details)
    }
}

impl<T: TemporaryTab> SetupUi for T {
    fn commit(mut self: Box<Self>) -> Result<Option<bool>, BrowserRefusal> {
        self.close().map_err(|error| self.abort(error))
    }

    fn rollback(self: Box<Self>, error: BrowserRefusal, _: bool) -> BrowserRefusal {
        self.abort(error)
    }
}

type Window = (i64, u64);
static BUSY: LazyLock<Mutex<HashSet<Window>>> = LazyLock::new(Default::default);

struct Reservation(Window);

impl Drop for Reservation {
    fn drop(&mut self) {
        BUSY.lock().unwrap().remove(&self.0);
    }
}

pub struct PendingSetup {
    pub effects: ExistingProfileSetupOutcome,
    ui: Option<Box<dyn SetupUi>>,
    reservation: Option<Reservation>,
}

fn failed(operation: &str, error: tokio::task::JoinError) -> BrowserRefusal {
    BrowserRefusal::new(
        BrowserRefusalCode::BrowserRouteUnavailable,
        format!("could not {operation}: {error}"),
    )
}

impl PendingSetup {
    pub fn new(effects: ExistingProfileSetupOutcome, ui: impl SetupUi) -> Self {
        Self {
            effects,
            ui: Some(Box::new(ui)),
            reservation: None,
        }
    }

    /// Reserve before touching the UI. Return the rollback guard from the
    /// worker itself so cancelling the waiter cannot lose a completed change.
    pub async fn open(
        request: ExistingProfileSetupRequest,
        descriptor: &'static BrowserSetupDescriptor,
        enable: impl FnOnce() -> Result<Self, BrowserRefusal> + Send + 'static,
    ) -> Result<Self, BrowserRefusal> {
        let key = (request.pid, request.window_id);
        if !BUSY.lock().unwrap().insert(key) {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserBindingAmbiguous,
                "another approved browser setup is already pending for this exact window",
            ));
        }
        let reservation = Reservation(key);
        tokio::task::spawn_blocking(move || {
            let mut setup = enable()?;
            setup.reservation = Some(reservation);
            Ok(setup)
        })
        .await
        .map_err(|error| {
            failed(
                &format!(
                    "inspect {}'s remote-debugging setup UI",
                    descriptor.product_name
                ),
                error,
            )
        })?
    }

    pub(super) async fn commit(mut self) -> Result<bool, BrowserRefusal> {
        let ui = self.ui.take().unwrap();
        tokio::task::spawn_blocking(move || {
            let _lease = self.reservation.take();
            Ok(ui.commit()?.unwrap_or(false))
        })
        .await
        .map_err(|error| failed("commit exact browser setup cleanup", error))?
    }

    pub(super) async fn rollback(mut self, error: BrowserRefusal) -> BrowserRefusal {
        let ui = self.ui.take().unwrap();
        tokio::task::spawn_blocking(move || {
            let _lease = self.reservation.take();
            ui.rollback(error, self.effects.endpoint.is_some())
        })
        .await
        .unwrap_or_else(|error| failed("roll back exact browser setup", error))
    }
}

impl Drop for PendingSetup {
    fn drop(&mut self) {
        let Some(ui) = self.ui.take() else { return };
        let reservation = self.reservation.take();
        let consent_possible = self.effects.endpoint.is_some();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::error!("existing-profile setup dropped outside a runtime; its pending setup was not rolled back");
            return;
        };
        runtime.spawn_blocking(move || {
            let _lease = reservation;
            let error = BrowserRefusal::new(
                BrowserRefusalCode::BrowserBindingStale,
                "the existing-profile setup request ended before commit; rolling back its exact pending setup",
            );
            ui.rollback(error, consent_possible)
        });
    }
}

/// A prompt can appear during a settings change. Both checks must run
/// even when the first dismissal already closed a prompt.
pub fn disable_and_dismiss(
    dismiss: impl Fn() -> Result<bool, BrowserRefusal>,
    disable: impl FnOnce() -> Result<bool, BrowserRefusal>,
) -> Result<bool, BrowserRefusal> {
    let before = dismiss()?;
    let closed = disable()?;
    let after = dismiss()?;
    Ok(before || closed || after)
}

pub async fn dismiss_abandoned<P, W>(
    pid: i64,
    window_id: u64,
    dismiss: fn(P, W) -> Result<bool, BrowserRefusal>,
) -> Result<bool, BrowserRefusal>
where
    P: TryFrom<i64> + Send + 'static,
    W: TryFrom<u64> + Send + 'static,
{
    let (Ok(pid), Ok(window_id)) = (pid.try_into(), window_id.try_into()) else {
        return Ok(false);
    };
    tokio::task::spawn_blocking(move || dismiss(pid, window_id))
        .await
        .map_err(|error| failed("close the abandoned browser consent prompt", error))?
}

impl ExistingProfileSetupRequest {
    pub fn descriptor(&self) -> Result<&'static BrowserSetupDescriptor, BrowserRefusal> {
        existing_profile_setup_descriptor(self.browser).ok_or_else(|| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!(
                    "approved existing-profile setup is not implemented for {:?}",
                    self.browser
                ),
            )
        })
    }
}

fn cleanup_error(
    mut error: BrowserRefusal,
    restored: bool,
    mut details: serde_json::Value,
) -> BrowserRefusal {
    details["restored_remote_debugging"] = restored.into();
    let cause = error.detail.take();
    error.with_detail(serde_json::json!({"setup_side_effects": details, "cause": cause}))
}

impl ExistingProfileSetupOutcome {
    pub fn rollback_error(&self, error: BrowserRefusal, restored: bool) -> BrowserRefusal {
        cleanup_error(error, restored, self.side_effects())
    }

    // The approved endpoint is private evidence, never an effect to publish.
    fn tab_effects(&self) -> serde_json::Value {
        serde_json::json!({
            "opened_setup_page": self.opened_setup_page,
            "closed_setup_page": self.closed_setup_page,
            "enabled_remote_debugging": self.enabled_remote_debugging,
            "focused_setup_address_field": self.focused_setup_address_field,
            "foregrounded_window": self.foregrounded_window,
            "injected_global_input": self.injected_global_input,
        })
    }

    pub(super) fn side_effects(&self) -> serde_json::Value {
        let mut details = self.tab_effects();
        details["used_bounded_pixel_fallback"] = self.used_bounded_pixel_fallback.into();
        details
    }
}

pub(super) async fn begin(
    native: &dyn NativeProfile,
    request: ExistingProfileSetupRequest,
) -> Result<PendingSetup, BrowserRefusal> {
    let descriptor = request.descriptor()?;
    let before = native.ports_before_setup(request.pid).await?;
    let mut pending = native.open_setup(request.clone(), descriptor).await?;
    let enabled = pending.effects.enabled_remote_debugging;
    match await_endpoint(native, &request, descriptor.product_name, &before, enabled).await {
        Ok(endpoint) => {
            pending.effects.endpoint = Some(endpoint);
            Ok(pending)
        }
        Err(error)
            if native.policy().restart_to_apply
                && enabled
                && error.code == BrowserRefusalCode::BrowserRequiresSetup =>
        {
            let mut effects = pending.effects.tab_effects();
            effects["closed_setup_page"] = pending.commit().await?.into();
            effects["restored_remote_debugging"] = false.into();
            let name = descriptor.product_name;
            Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserRequiresSetup,
                format!(
                    "remote debugging is now enabled for this {name} profile, but {name} only opens \
                     its debugging endpoint at startup. Restart the browser, then call \
                     browser_prepare again — the setting persists and does not need to be \
                     applied twice."
                ),
            ).with_detail(serde_json::json!({
                "restart_required": true,
                "remote_debugging_enabled": true,
                "setup_side_effects": effects,
            })))
        }
        Err(error) => Err(pending.rollback(error).await),
    }
}

async fn await_endpoint(
    native: &dyn NativeProfile,
    request: &ExistingProfileSetupRequest,
    name: &str,
    before: &[u16],
    enabled: bool,
) -> Result<OwnedEndpoint, BrowserRefusal> {
    let pid = request.pid;
    let policy = native.policy();
    let deadline = Instant::now() + policy.setup_timeout;
    let mut observation = None;
    loop {
        if let Some(endpoint) = active_port(native, pid, request.browser, false).await? {
            return Ok(endpoint);
        }
        let ports = native.ports(pid).await?;
        let mut discovered = probe_listeners(pid, &ports, policy, true).await?;
        // Browser-owned toggles can open an approval listener with no
        // /json/version response. Never infer one from an arbitrary old port.
        if discovered.is_none() {
            if let Some(port) = select_provisional_setup_port(
                &ports,
                before,
                policy.pre_enabled_listener && !enabled,
            )? {
                let detail = if before.contains(&port) {
                    "unique existing exact browser-pid listener bound to a pre-enabled exact setup page"
                } else {
                    "new PID-owned listener correlated with exact approved setup"
                };
                discovered = Some(OwnedEndpoint::listener(
                    pid,
                    port,
                    format!("ws://127.0.0.1:{port}/devtools/browser"),
                    detail,
                ));
            }
        }
        let now = Instant::now();
        if let Some(endpoint) = discovered {
            if policy.prefer_port_file_for.is_zero()
                || legacy_setup_endpoint_is_stable(
                    &mut observation,
                    &endpoint.ws_url,
                    now,
                    policy.prefer_port_file_for,
                )
            {
                return Ok(endpoint);
            }
            if now >= deadline {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                    format!("{name} did not keep one exact browser endpoint stable after the approved setup action"),
                ));
            }
        } else {
            observation = None;
            if now >= deadline {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRequiresSetup,
                    format!("{name} did not expose a uniquely PID-owned loopback endpoint after the exact setup action"),
                ));
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn select_provisional_setup_port(
    ports: &[u16],
    listeners_before: &[u16],
    setup_was_already_enabled: bool,
) -> Result<Option<u16>, BrowserRefusal> {
    let correlated = ports
        .iter()
        .copied()
        .filter(|port| !listeners_before.contains(port))
        .collect::<Vec<_>>();
    match correlated.as_slice() {
        [port] => Ok(Some(*port)),
        [] if setup_was_already_enabled => match ports {
            [] => Ok(None),
            [port] => Ok(Some(*port)),
            _ => Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserBindingAmbiguous,
                "the pre-enabled browser setup exposed multiple existing exact-pid loopback listeners",
            )),
        },
        [] => Ok(None),
        _ => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingAmbiguous,
            "the approved setup action exposed multiple newly correlated exact-pid listeners",
        )),
    }
}

fn legacy_setup_endpoint_is_stable(
    observation: &mut Option<(String, std::time::Instant)>,
    ws_url: &str,
    now: std::time::Instant,
    preference_window: Duration,
) -> bool {
    if let Some((observed_url, observed_at)) = observation.as_ref() {
        if observed_url == ws_url {
            return now.saturating_duration_since(*observed_at) >= preference_window;
        }
    }
    *observation = Some((ws_url.to_owned(), now));
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pre_enabled_setup_reuses_one_exact_pid_port_before_consent() {
        assert_eq!(
            select_provisional_setup_port(&[9222], &[9222], true).unwrap(),
            Some(9222)
        );
        assert_eq!(
            select_provisional_setup_port(&[9222], &[9222], false).unwrap(),
            None
        );
    }

    #[test]
    fn pre_enabled_setup_refuses_multiple_existing_exact_pid_ports() {
        assert_eq!(
            select_provisional_setup_port(&[9222, 9333], &[9222, 9333], true)
                .unwrap_err()
                .code,
            BrowserRefusalCode::BrowserBindingAmbiguous
        );
    }

    #[test]
    fn legacy_setup_endpoint_must_remain_exact_during_active_port_preference_window() {
        let start = std::time::Instant::now();
        let window = Duration::from_secs(1);
        let mut observation = None;

        assert!(!legacy_setup_endpoint_is_stable(
            &mut observation,
            "ws://127.0.0.1:9222/devtools/browser/first",
            start,
            window,
        ));
        assert!(!legacy_setup_endpoint_is_stable(
            &mut observation,
            "ws://127.0.0.1:9222/devtools/browser/first",
            start + Duration::from_millis(999),
            window,
        ));
        assert!(legacy_setup_endpoint_is_stable(
            &mut observation,
            "ws://127.0.0.1:9222/devtools/browser/first",
            start + window,
            window,
        ));
        assert!(!legacy_setup_endpoint_is_stable(
            &mut observation,
            "ws://127.0.0.1:9222/devtools/browser/second",
            start + window,
            window,
        ));
        assert!(legacy_setup_endpoint_is_stable(
            &mut observation,
            "ws://127.0.0.1:9222/devtools/browser/second",
            start + window + window,
            window,
        ));
    }

    #[tokio::test]
    async fn cancellation_releases_the_exact_window_after_rollback() {
        use tokio::sync::oneshot;
        struct Handle(oneshot::Sender<bool>);
        impl SetupUi for Handle {
            fn commit(self: Box<Self>) -> Result<Option<bool>, BrowserRefusal> {
                self.0.send(true).unwrap();
                Ok(Some(true))
            }
            fn rollback(
                self: Box<Self>,
                error: BrowserRefusal,
                consent_possible: bool,
            ) -> BrowserRefusal {
                assert!(!consent_possible);
                self.0.send(false).unwrap();
                error
            }
        }
        let request = ExistingProfileSetupRequest {
            pid: 42,
            window_id: 99,
            browser: super::super::BrowserProduct::GoogleChrome,
        };
        let descriptor = request.descriptor().unwrap();
        let key = (request.pid, request.window_id);
        let (tx, rx) = oneshot::channel();
        let (entered, started) = oneshot::channel();
        let (finish, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(PendingSetup::open(request.clone(), descriptor, move || {
            entered.send(()).unwrap();
            wait.recv().unwrap();
            Ok(PendingSetup::new(Default::default(), Handle(tx)))
        }));
        started.await.unwrap();
        task.abort();
        assert!(task.await.err().unwrap().is_cancelled());
        let other = PendingSetup::open(request.clone(), descriptor, || {
            panic!("overlap must refuse before native setup")
        })
        .await;
        assert_eq!(
            other.err().unwrap().code,
            BrowserRefusalCode::BrowserBindingAmbiguous
        );
        finish.send(()).unwrap();
        assert!(!rx.await.unwrap());
        // The reservation lives through rollback, including the notification above.
        tokio::time::timeout(Duration::from_secs(2), async {
            while BUSY.lock().unwrap().contains(&key) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let (tx, rx) = oneshot::channel();
        let pending = PendingSetup::open(request, descriptor, move || {
            Ok(PendingSetup::new(Default::default(), Handle(tx)))
        })
        .await
        .unwrap();
        assert!(pending.commit().await.unwrap());
        assert!(rx.await.unwrap());
        assert!(!BUSY.lock().unwrap().contains(&key));
    }
}
