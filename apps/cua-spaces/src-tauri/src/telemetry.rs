// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Usage telemetry for the Spaces app, on the SDK's telemetry
//! core (cua-telemetry): the same schema, install id, switches and
//! `$CUA_HOME/config.toml` setting as the `cua` CLI. The app shows the
//! first-run notice in its onboarding (nothing is sent before), and
//! Settings > Privacy turns it off.
//!
//! Only fixed feature names, funnel steps, the app core's telemetry
//! signals (`cua_spaces_app_core::telemetry`, the same ones the SwiftUI app
//! sends) and teleport outcomes are recorded here; never Space names, app
//! names outside the public catalog, paths, URLs or anything on screen.

use std::future::Future;
use std::path::Path;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use cua_spaces_app_core::telemetry::{self as app_telemetry, TelemetrySignal};
use cua_telemetry::events::{self, CallerKind, CallerKindSource, Outcome, TeleportOutcome};
use cua_telemetry::{link, NoticeMode, Telemetry};
use serde::Serialize;

static USAGE: OnceLock<Arc<UsageLink>> = OnceLock::new();

/// Bounded wait for each request of [`sync_account`].
const SYNC_BUDGET: Duration = Duration::from_secs(10);

/// This process's usage data and the account it is linked to.
///
/// Two clients send from here: the app's own and the SDK's (creates,
/// teleports, presence). Each keeps the install id in memory, so signing out
/// has to reset both, and nothing that began before it may link the account
/// again. Every use of the app's client and every change of account goes
/// through `gate`.
pub struct UsageLink {
    app: Telemetry,
    sdk: Telemetry,
    gate: RwLock<Gate>,
}

#[derive(Default)]
struct Gate {
    /// Changes with the signed-in account; an answer about an earlier one
    /// is dropped.
    epoch: u64,
    /// A sign-out is running: no account is asked for or linked.
    signing_out: bool,
}

/// A sign-out in progress ([`UsageLink::sign_out`]). Dropping it ends it.
#[must_use = "accounts are linked again once this is dropped"]
pub struct SignOut<'a>(&'a UsageLink);

impl Drop for SignOut<'_> {
    fn drop(&mut self) {
        let mut gate = self.0.gate.write().unwrap_or_else(PoisonError::into_inner);
        // Again: an SDK event under way when the sign-out began may have
        // linked the new install id to the old account.
        self.0.forget();
        gate.epoch += 1;
        gate.signing_out = false;
    }
}

impl UsageLink {
    pub fn new(app: Telemetry, sdk: Telemetry) -> Self {
        Self {
            app,
            sdk,
            gate: RwLock::default(),
        }
    }

    /// Uses the app's client; never while the account changes.
    fn with<R>(&self, f: impl FnOnce(&Telemetry) -> R) -> R {
        let _gate = self.gate.read().unwrap_or_else(PoisonError::into_inner);
        f(&self.app)
    }

    /// Unlinks both clients. When an account was linked, both also start
    /// over with one new install id. Call with the gate held for writing.
    fn forget(&self) {
        let clients = [&self.app, &self.sdk];
        let linked = clients.iter().any(|t| linked_account(t).is_some());
        for t in clients {
            // `forget_account` keeps a client's id in memory when the other
            // client already removed the link from disk; `reset_id` does not.
            let r = if linked {
                t.reset_id().map(drop)
            } else {
                t.forget_account()
            };
            if let Err(e) = r {
                tracing::warn!("could not unlink usage data: {e}");
            }
        }
    }

    /// Signs usage data out at once, and keeps it so until the returned
    /// guard is dropped (the session is gone by then).
    pub fn sign_out(&self) -> SignOut<'_> {
        let mut gate = self.gate.write().unwrap_or_else(PoisonError::into_inner);
        gate.epoch += 1;
        gate.signing_out = true;
        self.forget();
        SignOut(self)
    }

    /// Someone signed in. `switched`: from another account, without signing
    /// out of it first.
    pub fn signed_in(&self, switched: bool) {
        let mut gate = self.gate.write().unwrap_or_else(PoisonError::into_inner);
        gate.epoch += 1;
        if switched {
            self.forget();
        }
    }

    /// Asks `fetch` for the signed-in account's id (`Some(None)`: linking is
    /// off on the server; `None`: no answer) and links it, unless the
    /// account changed meanwhile. Nothing is asked while usage data is off.
    pub async fn sync_with<F, Fut>(&self, fetch: F)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<Option<String>>>,
    {
        let epoch = {
            let gate = self.gate.read().unwrap_or_else(PoisonError::into_inner);
            if gate.signing_out || !self.app.is_enabled() {
                return;
            }
            gate.epoch
        };
        let Some(id) = fetch().await else { return };
        let gate = self.gate.write().unwrap_or_else(PoisonError::into_inner);
        if gate.epoch != epoch {
            return;
        }
        // Another account is still linked (signed in by the CLI, say).
        if id.is_some() && linked_account(&self.app).is_some_and(|old| Some(&old) != id.as_ref()) {
            self.forget();
        }
        self.app.offer_account(id.as_deref());
    }
}

/// The account `t`'s install was linked to.
fn linked_account(t: &Telemetry) -> Option<String> {
    std::fs::read_to_string(t.state_dir()?.join(link::LINKED_FILE))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Creates the app's client for `home` (`$CUA_HOME`). Call once at start.
/// The SDK's own events from this process (creates, teleports, presence)
/// are the app's too, and wait for the same notice.
pub fn init(home: &Path) -> Arc<UsageLink> {
    USAGE
        .get_or_init(|| {
            let sdk = cua_telemetry::init("spaces_app", env!("CARGO_PKG_VERSION"));
            sdk.set_notice_mode(NoticeMode::External);
            let t = Telemetry::builder()
                .home(home)
                .product("spaces_app", env!("CARGO_PKG_VERSION"))
                .notice_mode(NoticeMode::External)
                .build();
            // `app_launched` now, or once the first run shows the notice.
            app_telemetry::start(&t);
            Arc::new(UsageLink::new(t, sdk.clone()))
        })
        .clone()
}

/// Runs `f` on the app's client, once there is one.
fn with<R>(f: impl FnOnce(&Telemetry) -> R) -> Option<R> {
    USAGE.get().map(|usage| usage.with(f))
}

/// Asks the Spaces API for the signed-in account's opaque id and hands it
/// to telemetry (CUA-1881). The state is the install's, in
/// `$CUA_HOME/telemetry`, so the app's and the SDK's clients both see it.
pub async fn sync_account(usage: &UsageLink, session: &crate::auth::SessionHandle) {
    let subject = || session.profile().and_then(|p| p.subject);
    usage
        .sync_with(|| async {
            let who = subject();
            let token = tokio::time::timeout(SYNC_BUDGET, session.get_valid_token(false))
                .await
                .ok()?
                .ok()?;
            let api = cua_host::spaces_api::SpacesApiClient::current().ok()?;
            let me = tokio::time::timeout(SYNC_BUDGET, api.me(&token))
                .await
                .ok()?
                .ok()?;
            // The CLI shares the session: it may have signed out meanwhile.
            (subject() == who).then_some(me.analytics_id)
        })
        .await;
}

/// Records signals the app core derived (both shells send them the same
/// way) and marks the day active.
pub fn record(signals: &[TelemetrySignal]) {
    with(|t| app_telemetry::record(t, signals));
}

/// Records a Spaces app feature (a fixed name; others are dropped).
pub fn feature(name: &str) {
    record(&app_telemetry::feature_used(name));
}

/// Records a funnel step.
pub fn step(name: &str, ok: bool) {
    record(&[TelemetrySignal::Step {
        step: name.into(),
        ok,
    }]);
}

/// Records a teleport the app ran itself. No broker verified this path, so
/// the caller kind is self-reported (`unknown` for the app).
pub fn teleport<T>(
    app_id: &str,
    capability: &str,
    move_kind: &str,
    started: Instant,
    r: &Result<T, String>,
    items: u64,
) {
    with(|t| capture_teleport(t, app_id, capability, move_kind, started, r, items));
}

fn capture_teleport<T>(
    t: &Telemetry,
    app_id: &str,
    capability: &str,
    move_kind: &str,
    started: Instant,
    r: &Result<T, String>,
    items: u64,
) {
    let info = events::TeleportInfo::new(
        app_id,
        capability,
        move_kind,
        CallerKind::self_reported(t.product()),
        CallerKindSource::SelfReported,
        "sdk",
    );
    t.capture(events::teleport_attempted(&info));
    let o = match r {
        Ok(_) => TeleportOutcome::Ok,
        Err(m) if m.contains("https://cua.ai/download") || m.contains("cua://keyvault") => {
            TeleportOutcome::RequiresCuaApp
        }
        Err(m) if m.to_ascii_lowercase().contains("declined") || m.contains("not approved") => {
            TeleportOutcome::ConsentDenied
        }
        Err(_) => TeleportOutcome::Error,
    };
    t.capture(events::teleport_completed(
        &info,
        o,
        started.elapsed(),
        items,
    ));
    if r.is_ok() {
        t.capture_step("first_teleport", Outcome::Ok);
    }
    t.capture_active_day();
}

/// Settings > Privacy.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryView {
    pub enabled: bool,
    /// Why (`env DO_NOT_TRACK`, `config <path>`, `default`, ...).
    pub source: String,
    /// `do_not_track`, `env`, `legacy_env`, `config`, `ci` or `default`.
    pub source_kind: String,
    pub notice_shown: bool,
    pub notice_text: String,
    pub docs_url: String,
    /// Show the one-time linking notice now (CUA-1881).
    pub link_notice_due: bool,
}

/// [`with`] for a command.
fn client<R>(f: impl FnOnce(&Telemetry) -> R) -> Result<R, String> {
    with(f).ok_or_else(|| "telemetry is not initialised".to_string())
}

fn view(t: &Telemetry) -> TelemetryView {
    t.refresh();
    let s = t.status();
    TelemetryView {
        enabled: s.enabled,
        source: s.source,
        source_kind: s.source_kind,
        notice_shown: s.notice_shown,
        notice_text: cua_telemetry::notice::TEXT.to_string(),
        docs_url: cua_telemetry::notice::DOCS_URL.to_string(),
        link_notice_due: t.link_notice_due(),
    }
}

/// The one-time linking notice (CUA-1881) as the web UI shows it: the words
/// from `cua_telemetry::link`, one copy for every shell, and whether it is
/// due now.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkNoticeView {
    pub due: bool,
    pub title: String,
    pub body: String,
    /// "Got it": keeps usage data on.
    pub ok_label: String,
    /// "Turn off usage data".
    pub turn_off_label: String,
    /// The link to what is collected.
    pub details_label: String,
    pub docs_url: String,
}

fn link_notice_view(due: bool) -> LinkNoticeView {
    LinkNoticeView {
        due,
        title: link::NOTICE_TITLE.into(),
        body: link::NOTICE_BODY.into(),
        ok_label: link::NOTICE_OK.into(),
        turn_off_label: link::NOTICE_TURN_OFF.into(),
        details_label: link::NOTICE_DETAILS.into(),
        docs_url: cua_telemetry::notice::DOCS_URL.into(),
    }
}

/// The one-time linking notice: its words and whether it is due now.
#[tauri::command]
pub fn telemetry_link_notice() -> Result<LinkNoticeView, String> {
    client(|t| {
        t.refresh();
        link_notice_view(t.link_notice_due())
    })
}

/// The one-time linking notice was closed (either button).
#[tauri::command]
pub fn telemetry_acknowledge_link_notice() -> Result<TelemetryView, String> {
    client(|t| {
        t.acknowledge_link_notice();
        view(t)
    })
}

#[tauri::command]
pub fn telemetry_status() -> Result<TelemetryView, String> {
    client(view)
}

/// The Settings switch: writes `[telemetry] enabled` to
/// `$CUA_HOME/config.toml` (the same setting as `cua telemetry off`).
#[tauri::command]
pub fn telemetry_set_enabled(enabled: bool) -> Result<TelemetryView, String> {
    client(|t| {
        t.set_enabled(enabled).map_err(|e| e.to_string())?;
        // The SDK's client in this process reads the same setting.
        cua_telemetry::global().refresh();
        Ok(view(t))
    })?
}

/// The onboarding showed the notice.
#[tauri::command]
pub fn telemetry_acknowledge_notice() -> Result<TelemetryView, String> {
    client(|t| {
        app_telemetry::acknowledge_notice(t);
        view(t)
    })
}

/// The first run left Welcome with its usage-data switch at `on`: writes the
/// machine's setting when it changed, then records that the notice was
/// shown. Nothing was sent before; with it off, nothing is after.
#[tauri::command]
pub fn telemetry_welcome_left(on: bool) -> Result<TelemetryView, String> {
    client(|t| {
        app_telemetry::welcome_left(t, on).map_err(|e| e.to_string())?;
        // The SDK's client in this process reads the same setting.
        cua_telemetry::global().refresh();
        Ok(view(t))
    })?
}

/// Signals the webview's core calls derived (`telemetry.*`: the first run,
/// Space creates, Storage, Share, enrollment, the New Space panel, the
/// updater). Fixed words only; anything outside the schema is dropped.
#[tauri::command]
pub fn telemetry_record_signals(signals: Vec<TelemetrySignal>) {
    record(&signals);
}

/// The app's interface language (`ui_locale` on the day's `cua_app_active`):
/// one of a fixed set, anything else is `other`. Nothing when telemetry is off.
#[tauri::command]
pub fn telemetry_set_ui_locale(locale: String) {
    with(|t| t.set_ui_locale(&locale));
}

/// A feature used in the webview (fixed names only).
#[tauri::command]
pub fn telemetry_record_feature(feature_name: String) {
    feature(&feature_name);
}

/// A funnel step reached in the webview (fixed names only).
#[tauri::command]
pub fn telemetry_record_step(step_name: String, ok: bool) {
    step(&step_name, ok);
}

/// A viewer's media session ended (the webview's `MediaSession` counters).
/// Sent as coarse buckets only (`cua_stream_stats`, sampled); nothing when
/// telemetry is off or the stream carried no video.
#[tauri::command]
pub fn telemetry_record_stream(codec: String, frames: u64, height: u32, duration_ms: u64) {
    if let Some(e) = stream_event(&codec, frames, height, duration_ms) {
        with(|t| t.capture(e));
    }
}

/// The webview decodes with WebCodecs over the media WebSocket; whether that
/// is hardware accelerated is not observable there.
fn stream_event(codec: &str, frames: u64, height: u32, duration_ms: u64) -> Option<events::Event> {
    events::stream_summary(
        "websocket",
        codec,
        None,
        frames,
        height,
        None,
        Duration::from_millis(duration_ms),
    )
}

/// Before the app exits: flush briefly, spool the rest.
pub fn shutdown() {
    with(|t| t.shutdown(Duration::from_millis(400)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_link_notice_carries_the_sdk_words_in_the_pages_shape() {
        let v = serde_json::to_value(link_notice_view(true)).unwrap();
        assert_eq!(v["due"], true);
        assert_eq!(v["title"], cua_telemetry::link::NOTICE_TITLE);
        assert_eq!(v["body"], cua_telemetry::link::NOTICE_BODY);
        assert_eq!(
            serde_json::to_value(link_notice_view(false)).unwrap()["due"],
            false
        );
    }

    use cua_telemetry::sink::MemorySink;

    const ACCT: &str = "acct_0123456789abcdef0123456789abcdef";
    const OTHER: &str = "acct_fedcba9876543210fedcba9876543210";

    fn quiet_client(home: &Path) -> (Telemetry, Arc<MemorySink>) {
        let sink = Arc::new(MemorySink::new());
        let t = Telemetry::builder()
            .env(|k| (k == "CUA_TELEMETRY_FORBID_NETWORK").then(|| "1".into()))
            .home(home)
            .sink(sink.clone())
            .product("spaces_app", "1.2.3")
            .notice_mode(NoticeMode::External)
            .foreground()
            .build();
        (t, sink)
    }

    struct Fixture {
        home: tempfile::TempDir,
        usage: UsageLink,
        app: Arc<MemorySink>,
        sdk: Arc<MemorySink>,
    }

    /// The app's and the SDK's clients on one install that saw the notice.
    fn fixture() -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let (t, app) = quiet_client(home.path());
        let (s, sdk) = quiet_client(home.path());
        t.acknowledge_notice();
        Fixture {
            usage: UsageLink::new(t, s),
            home,
            app,
            sdk,
        }
    }

    impl Fixture {
        /// Sends one event from each client; the ids they went out under.
        fn send(&self) -> [String; 2] {
            [(&self.usage.app, &self.app), (&self.usage.sdk, &self.sdk)].map(|(t, sink)| {
                t.capture(events::sandbox_deleted("local", Outcome::Ok, None));
                t.flush(Duration::from_secs(1));
                sink.events().last().unwrap()["distinct_id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
        }

        async fn link(&self, account: &str) {
            self.usage
                .sync_with(|| async { Some(Some(account.to_string())) })
                .await;
        }

        fn offered(&self) -> bool {
            let dir = self.home.path().join("telemetry");
            dir.join(link::ACCOUNT_FILE).exists() || dir.join(link::LINKED_FILE).exists()
        }

        /// The install ids `$identify` merged into `account`.
        fn merged_into(&self, account: &str) -> Vec<String> {
            [&self.app, &self.sdk]
                .iter()
                .flat_map(|s| s.events())
                .filter(|e| e["event"] == "$identify" && e["distinct_id"] == account)
                .map(|e| {
                    e["properties"]["$anon_distinct_id"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect()
        }
    }

    #[tokio::test]
    async fn signing_out_gives_both_clients_one_new_install_id() {
        let f = fixture();
        let before = f.send();
        assert_eq!(before[0], before[1]);
        f.link(ACCT).await;
        assert_eq!(f.send(), [ACCT, ACCT]);

        let signing_out = f.usage.sign_out();
        let during = f.send();
        assert!(!during.contains(&before[0]) && !during.contains(&ACCT.to_string()));
        drop(signing_out);

        let after = f.send();
        assert_eq!(after[0], after[1]);
        assert_ne!(
            after[0], before[0],
            "the old id was merged into the account"
        );
        assert_ne!(after[0], ACCT);
        assert_eq!(f.merged_into(ACCT), [before[0].clone()]);
    }

    #[tokio::test]
    async fn a_sign_out_while_the_account_is_asked_for_wins() {
        let f = fixture();
        f.usage
            .sync_with(|| async {
                drop(f.usage.sign_out());
                Some(Some(ACCT.to_string()))
            })
            .await;
        assert!(!f.offered(), "the late answer is dropped");
        assert!(!f.send().contains(&ACCT.to_string()));
    }

    #[tokio::test]
    async fn no_account_is_asked_for_while_signing_out() {
        let f = fixture();
        let signing_out = f.usage.sign_out();
        f.usage
            .sync_with(|| async { panic!("asked while signing out") })
            .await;
        drop(signing_out);
        f.link(ACCT).await;
        assert!(f.offered(), "the next sign-in links again");
    }

    #[tokio::test]
    async fn an_event_that_linked_during_the_sign_out_is_undone() {
        let f = fixture();
        f.link(ACCT).await;
        f.send();
        let signing_out = f.usage.sign_out();
        // What an SDK event that read the account just before leaves behind.
        let dir = f.home.path().join("telemetry");
        std::fs::write(dir.join(link::LINKED_FILE), format!("{ACCT}\n")).unwrap();
        let tainted = f.send();
        drop(signing_out);
        assert!(!f.offered());
        assert!(!tainted.contains(&f.send()[0]));
    }

    #[tokio::test]
    async fn switching_accounts_never_merges_them() {
        for switched in [true, false] {
            let f = fixture();
            f.link(ACCT).await;
            f.send();
            // `false`: the CLI signed in, so the app only sees another id.
            f.usage.signed_in(switched);
            if switched {
                assert!(!f.send().contains(&ACCT.to_string()));
            }
            f.link(OTHER).await;
            assert_eq!(f.send(), [OTHER, OTHER]);
            let (first, second) = (f.merged_into(ACCT), f.merged_into(OTHER));
            assert!(!first.is_empty() && !second.is_empty());
            assert!(second.iter().all(|id| !first.contains(id)));
        }
    }

    #[tokio::test]
    async fn signing_in_again_keeps_the_link() {
        let f = fixture();
        f.link(ACCT).await;
        f.send();
        f.usage.signed_in(false);
        assert_eq!(f.send(), [ACCT, ACCT]);
        f.link(ACCT).await;
        assert_eq!(f.merged_into(ACCT).len(), 1);
    }

    #[tokio::test]
    async fn the_core_signs_usage_data_out_with_the_session() {
        let f = fixture();
        f.link(ACCT).await;
        f.send();
        let usage = Arc::new(UsageLink::new(f.usage.app.clone(), f.usage.sdk.clone()));
        let mut cfg = crate::core::CoreConfig::hermetic(f.home.path());
        cfg.usage = Some(usage);
        let core = crate::core::AppCore::new(cfg);
        core.sign_out().await.unwrap();
        assert!(!f.offered());
        assert!(!f.send().contains(&ACCT.to_string()));
        // Signed out: nothing is asked for.
        core.sync_usage_link().await;
        assert!(!f.offered());
    }
}
