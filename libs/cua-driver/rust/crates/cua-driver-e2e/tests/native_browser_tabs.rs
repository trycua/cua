// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Own the X11 session and browser profiles. The selection oracle is the
//! native window title, independent of the driver's AT-SPI readback.
//! Run on a disposable X11 desktop with a private D-Bus session using
//! `cargo test --locked -p cua-driver-e2e --test native_browser_tabs -- --ignored`.
#![cfg(all(target_os = "linux", not(target_env = "musl")))]

use cua_driver_sdk::{BrowserEngineFamily, BrowserTabsStatus, CuaDriver, ExcludedAppsPolicy};
use cua_driver_testkit::{spawn_in_job, BrowserFixtureServer, ChildReaper};
use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[tokio::test]
#[ignore = "requires an isolated X11 desktop, AT-SPI and Google Chrome"]
async fn native_tab_inspection_and_selection_respect_window_privacy() {
    let first = BrowserFixtureServer::start(
        r#"<title>First fixture</title>
        <div role="tablist"><button role="tab">Page tab</button></div>
        <input aria-label="Address and search bar" value="https://page.example/secret">"#,
    );
    let second = BrowserFixtureServer::start("<title>Second fixture</title>");
    let other = BrowserFixtureServer::start("<title>Another window</title>");
    let root = tempfile::tempdir().unwrap();
    let driver = CuaDriver::create(None).unwrap();
    for (index, (mode, locale)) in [
        (None, "en-US"),
        (Some("--incognito"), "en-US"),
        (Some("--guest"), "en-US"),
        (Some("--incognito"), "pt-BR"),
        (Some("--guest"), "pt-BR"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut reaper = ChildReaper::new();
        let chrome = || {
            let mut cmd = Command::new("google-chrome");
            cmd.env("HOME", root.path())
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env("ACCESSIBILITY_ENABLED", "1")
                .env("NO_AT_BRIDGE", "0")
                .env("LANGUAGE", locale.replace('-', "_"))
                .arg(format!("--lang={locale}"))
                .args([
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--password-store=basic",
                    "--ozone-platform=x11",
                    "--force-renderer-accessibility",
                    "--disable-background-networking",
                    "--disable-component-update",
                    "--disable-gpu",
                ])
                .arg(format!(
                    "--user-data-dir={}/profile-{index}",
                    root.path().display()
                ))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd
        };
        let child = spawn_in_job(
            chrome()
                .args(mode)
                .arg(format!("{}?token=secret#fragment", first.page_url()))
                .arg(second.page_url()),
        )
        .unwrap();
        let pid = child.id();
        reaper.push(child);
        let window = || {
            platform_linux::x11::list_windows(Some(pid))
                .into_iter()
                .find(|w| w.title.contains("fixture"))
        };
        let until = Instant::now() + Duration::from_secs(12);
        let (id, report) = loop {
            if let Some(native) = window() {
                let result = driver.browser_window_tabs(pid, native.xid).await.unwrap();
                if result.status == BrowserTabsStatus::Private
                    || result.status == BrowserTabsStatus::Available
                        && (mode.is_some()
                            || result
                                .tabs
                                .iter()
                                .any(|t| t.title.as_deref() == Some("Second fixture")))
                {
                    break (native.xid, result);
                }
            }
            assert!(
                Instant::now() < until,
                "no native tab strip for {mode:?} in {locale}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(report.product.as_deref(), Some("google_chrome"));
        assert_eq!(report.family, BrowserEngineFamily::Chromium);
        if mode.is_some() {
            assert_eq!(report.status, BrowserTabsStatus::Private);
            assert_eq!(report.is_private, Some(true));
            assert!(
                report.tabs.is_empty() && report.page.is_none() && report.active_tab_ref.is_none()
            );
            assert!(driver
                .select_browser_tab(pid, id, "forged".into())
                .await
                .is_err());
            continue;
        }
        assert_eq!(report.is_private, Some(false));
        assert_eq!(report.tabs.len(), 2, "{report:?}");
        let page = report.page.as_ref().unwrap();
        assert_eq!(page.title.as_deref(), Some("First fixture"));
        assert_eq!(page.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(
            page.url.as_deref(),
            first.page_url().strip_suffix("/fixture")
        );
        assert!(!serde_json::to_string(&report).unwrap().contains("secret"));
        let next = report
            .tabs
            .iter()
            .find(|t| t.title.as_deref() == Some("Second fixture"))
            .unwrap();
        assert!(driver
            .select_browser_tab(pid, id, "forged".into())
            .await
            .is_err());
        let selected = driver
            .select_browser_tab(pid, id, next.tab_ref.clone())
            .await
            .unwrap();
        assert_eq!(selected.tab_ref, next.tab_ref);
        while !window().is_some_and(|w| w.xid == id && w.title.contains("Second fixture")) {
            assert!(Instant::now() < until, "X11 did not see the selected tab");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let after = driver.browser_window_tabs(pid, id).await.unwrap();
        assert_eq!(after.active_tab_ref.as_ref(), Some(&next.tab_ref));

        // Chrome hands the second launch to this same browser process. A
        // process-wide privacy check or a first-window shortcut is incorrect.
        reaper.push(
            spawn_in_job(
                chrome()
                    .args(["--incognito", "--new-window"])
                    .arg(other.page_url()),
            )
            .unwrap(),
        );
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let other_window = platform_linux::x11::list_windows(Some(pid))
                .into_iter()
                .find(|w| w.xid != id && w.title.contains("Another window"));
            if let Some(native) = other_window {
                let private = driver.browser_window_tabs(pid, native.xid).await.unwrap();
                assert!(
                    private.tabs.is_empty()
                        && private.page.is_none()
                        && private.active_tab_ref.is_none()
                );
                let visible = driver.browser_window_tabs(pid, id).await.unwrap();
                if private.status == BrowserTabsStatus::Private
                    && visible.status == BrowserTabsStatus::Available
                {
                    assert_eq!(visible.active_tab_ref, after.active_tab_ref);
                    assert_eq!(visible.tabs.len(), 2);
                    assert!(driver
                        .select_browser_tab(pid, native.xid, next.tab_ref.clone())
                        .await
                        .is_err());
                    break;
                }
            }
            assert!(
                Instant::now() < until,
                "could not distinguish the two browser windows"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let excluded = CuaDriver::create_with_excluded_apps(ExcludedAppsPolicy {
            exclude_pids: vec![pid],
            ..Default::default()
        })
        .unwrap();
        for (tool, args) in [
            (
                "browser_window_tabs",
                serde_json::json!({"pid":pid, "window_id":id}),
            ),
            (
                "select_browser_tab",
                serde_json::json!({"pid":pid, "window_id":id, "tab_ref":next.tab_ref}),
            ),
        ] {
            let result = excluded
                .call_tool(tool.into(), args.to_string())
                .await
                .unwrap();
            assert!(
                result.is_error && result.raw_json.contains("app_excluded"),
                "{result:?}"
            );
            assert!(!result.raw_json.contains("fixture"));
        }
        excluded.shutdown().await.unwrap();
    }
    driver.shutdown().await.unwrap();
}
