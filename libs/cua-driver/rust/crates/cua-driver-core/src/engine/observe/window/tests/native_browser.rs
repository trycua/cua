// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::{
    browser::tabs::{BrowserQuery, BrowserReport, TabDecision, TabStrip},
    default_apps::{Candidate, Category},
    driver::tests::ApproveFirst,
    Driver, Policy, Refusal as Rejected, Session,
};
use cua_driver_contract::{BrowserEngineFamily, BrowserTabsStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

#[derive(Default)]
pub(super) struct Fixture {
    private: AtomicBool,
    unknown_mode: AtomicBool,
    duplicate: AtomicBool,
    unconfirmed: AtomicBool,
    replaced: AtomicBool,
    remove_policy: Mutex<Option<std::path::PathBuf>>,
    scans: AtomicUsize,
    presses: AtomicUsize,
    defaults: Mutex<Vec<Option<&'static str>>>,
    launches: Mutex<Vec<Launch>>,
}

const HELIUM: &str = "net.imput.helium";
const WEB: &str = "https://example.org/a?keep=original#fragment";

impl Fixture {
    pub(super) fn candidates(&self) -> Arc<[Candidate]> {
        let mut defaults = self.defaults.lock().unwrap();
        let mut apps = vec![Candidate::new("Safari".into(), "com.apple.Safari".into())];
        let next = match defaults.len() {
            0 => Some(HELIUM),
            1 => defaults[0],
            _ => defaults.remove(0),
        };
        if let Some(id) = next {
            let mut app = Candidate::new("Browser fixture".into(), id.into());
            app.alias("browser-alias".into());
            app.pids.push(4);
            app.handlers.push(Category::Browser);
            apps.push(app);
        }
        apps.into()
    }

    pub(super) fn record(&self, launch: Launch) {
        self.launches.lock().unwrap().push(launch);
    }

    pub(super) fn inspect(&self, query: &BrowserQuery<'_>) -> Result<BrowserReport, Refusal> {
        self.scans.fetch_add(1, SeqCst);
        let window = if self.unknown_mode.load(SeqCst) {
            "Editing - Helium (Unrecognized)"
        } else {
            "Editing"
        };
        let mut strip = TabStrip::new(window).unwrap();
        strip.tab(query, &1, Some("Editing"), Some(true), 1);
        let id = if self.duplicate.load(SeqCst) { 1 } else { 2 };
        strip.tab(
            query,
            &id,
            Some("Go to https://a:pw@example.org/reset?q=secret"),
            Some(false),
            id,
        );
        strip.address("https://u:pw@example.org/reset/token?q=secret#cred".into());
        if self.private.load(SeqCst) {
            // A late toolbar marker must discard everything collected so far.
            strip.note("Incognito");
        }
        if let Some(path) = self.remove_policy.lock().unwrap().take() {
            std::fs::remove_file(path).unwrap();
        }
        match query.resolve(strip)? {
            TabDecision::Report(report) => Ok(report),
            TabDecision::Select(_) => {
                query.admit_selection(|_| Some(u64::from(self.replaced.load(SeqCst))))?;
                self.presses.fetch_add(1, SeqCst);
                query.confirmed(!self.unconfirmed.load(SeqCst))
            }
        }
    }
}

fn desktop<const OS: char>() -> Fake<OS> {
    Fake::on(Desktop {
        browser: Some(Fixture::default()),
        ..Default::default()
    })
}

fn session<const OS: char>(os: &Fake<OS>, policy: Policy) -> Arc<Session<Fake<OS>>> {
    Arc::new(Driver::new(os.clone(), policy)).session(crate::Policy::allow_all())
}

fn reason(error: Rejected, expected: &str) {
    let Rejected::Failed(result) = error else {
        panic!("expected a structured refusal, got {error:?}");
    };
    let fields = result.structured_content.as_ref().unwrap();
    assert!(
        fields["reason"] == expected || fields["code"] == expected,
        "{fields}"
    );
    let raw = serde_json::to_string(&result).unwrap();
    for hidden in ["secret", "Editing", "browser-alias", WEB] {
        assert!(!raw.contains(hidden));
    }
}

#[tokio::test]
async fn non_browser_and_mismatched_windows_never_reach_the_native_walker() {
    // This fake has no browser provider. Any attempt to scan a window panics.
    let os = Fake::<LINUX>::on(Desktop::default());
    let s = session(&os, Policy::allow_all());
    let report = s.browser_window_tabs(4, 9).await.unwrap();
    assert_eq!(report.status, BrowserTabsStatus::NotBrowser);
    assert!(!report.is_browser);
    assert_eq!(report.family, BrowserEngineFamily::Unknown);
    assert!(report.product.is_none() && report.is_private.is_none());
    assert!(report.tabs.is_empty() && report.page.is_none() && report.active_tab_ref.is_none());
    reason(
        s.select_browser_tab(4, 9, "anything".into())
            .await
            .unwrap_err(),
        "browser_tabs_unavailable",
    );
    reason(
        s.browser_window_tabs(5, 9).await.unwrap_err(),
        "window_pid_mismatch",
    );
    reason(
        s.select_browser_tab(5, 9, "anything".into())
            .await
            .unwrap_err(),
        "window_pid_mismatch",
    );
}

#[tokio::test]
async fn native_refs_are_bound_to_session_window_and_process_incarnation() {
    let os = desktop::<MACOS>();
    let fixture = os.0.browser.as_ref().unwrap();
    let first = session(&os, Policy::allow_all());
    let second = session(&os, Policy::allow_all());
    let report = first.browser_window_tabs(4, 9).await.unwrap();
    assert_eq!(report.product.as_deref(), Some("helium"));
    assert_eq!(report.family, BrowserEngineFamily::Chromium);
    assert_eq!(report.status, BrowserTabsStatus::Available);
    assert_eq!(report.is_private, Some(false));
    assert_eq!(
        report.active_tab_ref.as_ref(),
        Some(&report.tabs[0].tab_ref)
    );
    assert_eq!(
        report.page.as_ref().unwrap().url.as_deref(),
        Some("https://example.org")
    );
    assert_eq!(report.tabs[1].title, None);
    assert!(!serde_json::to_string(&report).unwrap().contains("secret"));
    let key = report.tabs[1].tab_ref.clone();
    first.select_browser_tab(4, 9, key.clone()).await.unwrap();
    fixture.replaced.store(true, SeqCst);
    reason(
        first
            .select_browser_tab(4, 9, key.clone())
            .await
            .unwrap_err(),
        "browser_tabs_unavailable",
    );
    fixture.replaced.store(false, SeqCst);
    reason(
        second
            .select_browser_tab(4, 9, key.clone())
            .await
            .unwrap_err(),
        "stale_browser_tab",
    );
    reason(
        first
            .select_browser_tab(4, 10, key.clone())
            .await
            .unwrap_err(),
        "stale_browser_tab",
    );
    os.0.generation.store(42, SeqCst);
    reason(
        first.select_browser_tab(4, 9, key).await.unwrap_err(),
        "stale_browser_tab",
    );
    assert_eq!(fixture.presses.load(SeqCst), 1);
}

#[tokio::test]
async fn native_tabs_require_the_specific_window_in_a_bounded_session() {
    let os = desktop::<MACOS>();
    let s = session(&os, Policy::parse(r#"{"rules":[
        {"tool":"browser_window_tabs","decision":"allow","constraints":{"pid":{"allowed":[4]},"window_id":{"allowed":[9]}}},
        {"tool":"select_browser_tab","decision":"allow","constraints":{"pid":{"allowed":[4]},"window_id":{"allowed":[9]}}}
    ]}"#).unwrap());
    let tab = s
        .browser_window_tabs(4, 9)
        .await
        .unwrap()
        .active_tab_ref
        .unwrap();
    s.select_browser_tab(4, 9, tab.clone()).await.unwrap();
    assert!(matches!(
        s.browser_window_tabs(4, 10).await,
        Err(Rejected::Denied(_))
    ));
    assert!(matches!(
        s.select_browser_tab(4, 10, tab).await,
        Err(Rejected::Denied(_))
    ));
    let fixture = os.0.browser.as_ref().unwrap();
    assert_eq!(fixture.scans.load(SeqCst), 2);
    assert_eq!(fixture.presses.load(SeqCst), 1);
}

#[tokio::test]
async fn private_and_ambiguous_strips_publish_no_metadata_and_cannot_be_pressed() {
    let os = desktop::<LINUX>();
    let fixture = os.0.browser.as_ref().unwrap();
    let s = session(&os, Policy::allow_all());
    let tab = s
        .browser_window_tabs(4, 9)
        .await
        .unwrap()
        .active_tab_ref
        .unwrap();
    for (flag, expected, refusal) in [
        (
            &fixture.private,
            BrowserTabsStatus::Private,
            "private_browser_window",
        ),
        (
            &fixture.unknown_mode,
            BrowserTabsStatus::Unknown,
            "browser_tabs_unavailable",
        ),
        (
            &fixture.duplicate,
            BrowserTabsStatus::Unknown,
            "browser_tabs_unavailable",
        ),
    ] {
        flag.store(true, SeqCst);
        let report = s.browser_window_tabs(4, 9).await.unwrap();
        assert_eq!(report.status, expected);
        assert_eq!(
            report.is_private,
            (expected == BrowserTabsStatus::Private).then_some(true)
        );
        assert!(report.tabs.is_empty() && report.active_tab_ref.is_none() && report.page.is_none());
        reason(
            s.select_browser_tab(4, 9, tab.clone()).await.unwrap_err(),
            refusal,
        );
        flag.store(false, SeqCst);
    }
    assert_eq!(fixture.presses.load(SeqCst), 0);
    fixture.unconfirmed.store(true, SeqCst);
    reason(
        s.select_browser_tab(4, 9, tab).await.unwrap_err(),
        "browser_tab_selection_unconfirmed",
    );
    assert_eq!(fixture.presses.load(SeqCst), 1);
}

fn launch() -> Launch {
    Launch::parse(&json!({"urls":[WEB]})).unwrap()
}

#[tokio::test]
async fn exclusions_apply_before_observing_or_acting_and_do_not_select_a_fallback() {
    let os = desktop::<MACOS>();
    let fixture = os.0.browser.as_ref().unwrap();
    for rule in [
        json!({"exclude_pids":[4]}),
        json!({"exclude_bundle_ids":["net.imput.helium"]}),
    ] {
        let s = session(
            &os,
            Policy::parse(
                &json!({"rules":[{"tool":"*","decision":"allow"}],"excluded_apps":rule})
                    .to_string(),
            )
            .unwrap(),
        );
        reason(
            s.browser_window_tabs(4, 9).await.unwrap_err(),
            "app_excluded",
        );
        reason(
            s.select_browser_tab(4, 9, "anything".into())
                .await
                .unwrap_err(),
            "app_excluded",
        );
        reason(s.run(launch()).await.unwrap_err(), "app_excluded");
    }
    let s = session(
        &os,
        Policy::parse(r#"{"rules":[{"tool":"*","decision":"allow"}],"excluded_apps":{"exclude_bundle_ids":["browser-alias"]}}"#).unwrap(),
    );
    assert_eq!(
        s.default_apps().await.unwrap().browser.unwrap().identifier,
        "com.apple.Safari"
    );
    reason(s.run(launch()).await.unwrap_err(), "app_excluded");
    assert_eq!(fixture.scans.load(SeqCst), 0);
    assert!(fixture.launches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn policy_loss_during_a_native_walk_discards_the_read_and_prevents_the_press() {
    let os = desktop::<LINUX>();
    let fixture = os.0.browser.as_ref().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.yaml");
    let policy =
        r#"{"rules":[{"tool":"*","decision":"allow"}],"excluded_apps":{"exclude_pids":[91]}}"#;
    std::fs::write(&path, policy).unwrap();
    let s = session(&os, Policy::from_file(&path).unwrap());
    let tab = s
        .browser_window_tabs(4, 9)
        .await
        .unwrap()
        .active_tab_ref
        .unwrap();
    *fixture.remove_policy.lock().unwrap() = Some(path.clone());
    reason(
        s.browser_window_tabs(4, 9).await.unwrap_err(),
        "exclusion_policy_unavailable",
    );
    std::fs::write(&path, policy).unwrap();
    *fixture.remove_policy.lock().unwrap() = Some(path);
    reason(
        s.select_browser_tab(4, 9, tab).await.unwrap_err(),
        "exclusion_policy_unavailable",
    );
    assert_eq!(fixture.scans.load(SeqCst), 3);
    assert_eq!(fixture.presses.load(SeqCst), 0);
}

#[tokio::test]
async fn default_launch_requires_a_native_handler_and_an_unchanged_recipient() {
    let os = desktop::<MACOS>();
    let fixture = os.0.browser.as_ref().unwrap();
    let s = session(&os, Policy::allow_all());
    *fixture.defaults.lock().unwrap() = vec![None];
    reason(
        s.run(launch()).await.unwrap_err(),
        "default_browser_unavailable",
    );
    *fixture.defaults.lock().unwrap() = vec![Some(HELIUM), Some("org.example.Other")];
    reason(
        s.run(launch()).await.unwrap_err(),
        "default_browser_changed",
    );
    *fixture.defaults.lock().unwrap() = vec![Some("com.trycua.driver")];
    reason(s.run(launch()).await.unwrap_err(), "protected_host");
    let mut explicit = launch();
    explicit.name = Some("Named browser".into());
    s.run(explicit).await.unwrap();
    let launched = fixture.launches.lock().unwrap();
    assert_eq!(launched.len(), 1);
    assert_eq!(launched[0].name.as_deref(), Some("Named browser"));
    assert!(launched[0].bundle_id.is_none());
}

#[tokio::test]
async fn confirmation_covers_the_exact_urls_and_native_recipient() {
    let os = desktop::<WINDOWS>();
    let fixture = os.0.browser.as_ref().unwrap();
    let mut driver = Driver::new(os.clone(), Policy::allow_all());
    let ui = Arc::new(ApproveFirst::default());
    driver.services.ui = Some(ui.clone());
    let s = Arc::new(driver)
        .session(Policy::parse(r#"{"rules":[{"tool":"launch_app","decision":"ask"}]}"#).unwrap());
    s.run(launch()).await.unwrap();
    let mut changed = launch();
    changed.urls[0].push('x');
    assert!(s.run(changed).await.is_err());
    *fixture.defaults.lock().unwrap() = vec![Some("org.example.Other")];
    assert!(s.run(launch()).await.is_err());
    let prompts = ui.0.lock().unwrap();
    assert_eq!(prompts.len(), 3);
    assert_eq!(prompts[0].target, HELIUM);
    assert_eq!(prompts[2].target, "org.example.Other");
    let launched = fixture.launches.lock().unwrap();
    assert_eq!(launched.len(), 1);
    assert_eq!(launched[0].bundle_id.as_deref(), Some(HELIUM));
    assert_eq!(launched[0].urls, [WEB]);
}

#[tokio::test]
async fn resolved_target_rules_and_url_constraints_cannot_be_bypassed() {
    let os = desktop::<MACOS>();
    let deny = Policy::parse(r#"{"rules":[
        {"tool":"launch_app","decision":"deny","constraints":{"bundle_id":{"allowed":["net.imput.helium"]}}}, {"tool":"*","decision":"allow"}
    ]}"#).unwrap();
    assert!(matches!(
        session(&os, deny).run(launch()).await,
        Err(Rejected::Denied(_))
    ));
    let restricted = session(&os, Policy::parse(r#"{"rules":[{"tool":"launch_app","decision":"allow","constraints":{"urls":{"allowed":[[]]}}}]}"#).unwrap());
    assert!(matches!(
        restricted.run(launch()).await,
        Err(Rejected::Denied(_))
    ));
    assert!(os
        .0
        .browser
        .as_ref()
        .unwrap()
        .launches
        .lock()
        .unwrap()
        .is_empty());
}
