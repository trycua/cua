// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Own the X11 session and browser profiles. The selection oracle is the
//! native window title, independent of the driver's AT-SPI readback.
//! Run on a disposable X11 desktop with a private D-Bus session using
//! `cargo test --locked -p cua-driver-e2e --test native_browser_tabs -- --ignored --test-threads=1`.
#![cfg(all(target_os = "linux", not(target_env = "musl")))]

use cua_driver_sdk::{BrowserEngineFamily, BrowserTabsStatus, BrowserWindowTabs, CuaDriver};
use cua_driver_testkit::{spawn_in_job, BrowserFixtureServer, ChildReaper};
use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn pages() -> (BrowserFixtureServer, BrowserFixtureServer) {
    let first = BrowserFixtureServer::start(
        r#"<title>First fixture</title>
        <div role="tablist"><button role="tab">Page tab</button></div>
        <input aria-label="Address and search bar" value="https://page.example/secret">"#,
    );
    let second = BrowserFixtureServer::start("<title>Second fixture</title>");
    (first, second)
}

#[tokio::test]
#[ignore = "requires an isolated X11 desktop, AT-SPI and Google Chrome"]
async fn native_tab_inspection_and_selection_respect_window_privacy() {
    let (first, second) = pages();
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
        let report = wait_for_strip(&driver, pid, mode.is_some()).await;
        let id = report.window_id;
        assert_eq!(report.product.as_deref(), Some("google_chrome"));
        assert_eq!(report.family, BrowserEngineFamily::Chromium);
        if mode.is_some() {
            check_private(&driver, &report).await;
            continue;
        }
        check_page(&report, "First fixture", &first);
        let after = switch_to(&driver, &report, "Second fixture", &second).await;
        let next = after.active_tab_ref.as_ref().unwrap();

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
                        .select_browser_tab(pid, native.xid, next.clone())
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
        let excluded = CuaDriver::create(None).unwrap();
        excluded.set_policy(serde_json::json!({"rules":[{"tool":"*","decision":"allow"}],"excluded_apps":{"exclude_pids":[pid]}}).to_string()).await.unwrap();
        for (tool, args) in [
            (
                "browser_window_tabs",
                serde_json::json!({"pid":pid, "window_id":id}),
            ),
            (
                "select_browser_tab",
                serde_json::json!({"pid":pid, "window_id":id, "tab_ref":next}),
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

#[tokio::test]
#[ignore = "requires isolated X11, AT-SPI and Firefox without a first-run dialog"]
async fn firefox_switches_tabs_and_only_reports_the_showing_document() {
    let (first, second) = pages();
    let driver = CuaDriver::create(None).unwrap();
    for private in [false, true] {
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(
            profile.path().join("user.js"),
            r#"user_pref("accessibility.force_disabled", -1);
            user_pref("dom.ipc.processPrelaunch.enabled", false);
            user_pref("dom.ipc.processCount", 1);
            user_pref("dom.ipc.processCount.webIsolated", 1);
            user_pref("browser.startup.page", 0);
            user_pref("browser.newtabpage.enabled", false);
            user_pref("browser.shell.checkDefaultBrowser", false);
            user_pref("browser.startup.homepage_override.mstone", "ignore");
            user_pref("browser.aboutwelcome.enabled", false);
            user_pref("datareporting.policy.dataSubmissionEnabled", false);
            user_pref("network.captive-portal-service.enabled", false);
            user_pref("network.dns.disablePrefetch", true);
            user_pref("network.proxy.type", 1);
            user_pref("network.proxy.socks", "127.0.0.1");
            user_pref("network.proxy.socks_port", 1);
            user_pref("network.proxy.socks_remote_dns", true);
            user_pref("network.proxy.no_proxies_on", "127.0.0.1,localhost");"#,
        )
        .unwrap();
        let mut cmd = Command::new("firefox");
        cmd.env("HOME", profile.path())
            .env("XDG_CONFIG_HOME", profile.path().join("config"))
            .env("XDG_CACHE_HOME", profile.path().join("cache"))
            .env("MOZ_ENABLE_WAYLAND", "0")
            .env("LP_NUM_THREADS", "1")
            .env("ACCESSIBILITY_ENABLED", "1")
            .env("NO_AT_BRIDGE", "0")
            .args(["--no-remote", "--profile"])
            .arg(profile.path())
            .arg(if private {
                "--private-window"
            } else {
                "--new-window"
            })
            .arg(format!("{}?token=secret#fragment", first.page_url()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if !private {
            cmd.arg("--new-tab").arg(second.page_url());
        }
        let mut reaper = ChildReaper::new();
        let child = spawn_in_job(&mut cmd).unwrap();
        let pid = child.id();
        reaper.push(child);
        let report = wait_for_strip(&driver, pid, private).await;
        assert_eq!(report.product.as_deref(), Some("firefox"));
        assert_eq!(report.family, BrowserEngineFamily::Gecko);
        if private {
            check_private(&driver, &report).await;
        } else {
            // Firefox opens the second tab in front. The two loopback
            // origins differ, so the active tab's URL is independently tested.
            check_page(&report, "Second fixture", &second);
            switch_to(&driver, &report, "First fixture", &first).await;
        }
    }
    driver.shutdown().await.unwrap();
}

async fn wait_for_strip(driver: &CuaDriver, pid: u32, private: bool) -> BrowserWindowTabs {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(native) = platform_linux::x11::list_windows(Some(pid))
            .into_iter()
            .find(|w| w.title.contains("fixture"))
        {
            let report = driver.browser_window_tabs(pid, native.xid).await.unwrap();
            // Gecko publishes tab selection before the newly showing
            // document. Wait for its first URL without filtering the value.
            // A private fixture must never yield any regular-window data.
            let loaded = report.page.as_ref().is_some_and(|page| page.url.is_some())
                && ["First fixture", "Second fixture"].iter().all(|title| {
                    report
                        .tabs
                        .iter()
                        .any(|t| t.title.as_deref() == Some(*title))
                });
            if report.status == BrowserTabsStatus::Private
                || report.status == BrowserTabsStatus::Available && (private || loaded)
            {
                return report;
            }
        }
        assert!(Instant::now() < until, "no native tab strip for pid {pid}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn check_private(driver: &CuaDriver, report: &BrowserWindowTabs) {
    assert_eq!(report.status, BrowserTabsStatus::Private);
    assert_eq!(report.is_private, Some(true));
    assert!(report.tabs.is_empty() && report.page.is_none() && report.active_tab_ref.is_none());
    assert!(driver
        .select_browser_tab(report.pid, report.window_id, "forged".into())
        .await
        .is_err());
}

fn check_page(report: &BrowserWindowTabs, title: &str, server: &BrowserFixtureServer) {
    assert_eq!(report.is_private, Some(false));
    assert_eq!(report.tabs.len(), 2, "{report:?}");
    let page = report.page.as_ref().unwrap();
    assert_eq!(page.title.as_deref(), Some(title));
    assert_eq!(page.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(
        page.url.as_deref(),
        server.page_url().strip_suffix("/fixture")
    );
    assert!(!serde_json::to_string(report).unwrap().contains("secret"));
}

async fn switch_to(
    driver: &CuaDriver,
    report: &BrowserWindowTabs,
    title: &str,
    server: &BrowserFixtureServer,
) -> BrowserWindowTabs {
    let (pid, id) = (report.pid, report.window_id);
    let next = report
        .tabs
        .iter()
        .find(|t| t.title.as_deref() == Some(title))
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
    let until = Instant::now() + Duration::from_secs(5);
    while !platform_linux::x11::list_windows(Some(pid))
        .iter()
        .any(|w| w.xid == id && w.title.contains(title))
    {
        assert!(Instant::now() < until, "X11 did not see the selected tab");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let after = wait_for_strip(driver, pid, false).await;
    assert_eq!(after.window_id, id);
    assert_eq!(after.active_tab_ref.as_ref(), Some(&next.tab_ref));
    check_page(&after, title, server);
    after
}
