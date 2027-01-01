// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_sdk::{
    ConfiguredDriverOptions, CuaDriver, DefaultApps, ExcludedAppsPolicy,
    RuntimeAuthorizationOptions, SessionPermissionMode, TrustedSessionOptions,
};

async fn trusted_defaults() -> DefaultApps {
    let driver = CuaDriver::create_configured(ConfiguredDriverOptions {
        authorization: RuntimeAuthorizationOptions {
            allowed_modes: vec![SessionPermissionMode::Standard],
            compatibility_mode: SessionPermissionMode::Standard,
            compatibility_capability_manifest_path: None,
            unrestricted_acknowledged: false,
            max_session_ttl_seconds: 60,
            max_idle_ttl_seconds: 30,
        },
    })
    .unwrap();
    let session = driver
        .create_trusted_session(TrustedSessionOptions {
            public_session: "preferred-apps".into(),
            mode: SessionPermissionMode::Standard,
            ttl_seconds: 60,
            idle_ttl_seconds: 30,
            capability_manifest_path: None,
        })
        .unwrap();
    let apps = session.default_apps().await.unwrap();
    session.close();
    driver.shutdown().await.unwrap();
    apps
}

/// Time the public embedded call, including native dispatch and decoding, but
/// excluding driver construction. Do not write personal app names to CI logs.
#[tokio::test]
#[ignore = "read-only timing probe on the current desktop"]
async fn default_apps_latency() {
    use std::time::Instant;
    let driver = CuaDriver::create(None).unwrap();
    let start = Instant::now();
    let defaults = driver.default_apps().await.unwrap();
    let cold = start.elapsed();
    let categories = serde_json::to_value(defaults).unwrap();
    let categories = categories.as_object().unwrap();
    let handlers = categories
        .values()
        .filter(|app| app["source"] == "os_default")
        .count();
    let mut samples = Vec::new();
    for _ in 0..100 {
        let start = Instant::now();
        std::hint::black_box(driver.default_apps().await.unwrap());
        samples.push(start.elapsed());
    }
    samples.sort();
    eprintln!(
        "{} categories, {handlers} OS handlers, cold {cold:?}, 100 warm calls p50 {:?}, p95 {:?}",
        categories.len(),
        samples[49],
        samples[94]
    );
    driver.shutdown().await.unwrap();
}

#[tokio::test]
#[ignore = "read-only policy check against the current desktop"]
async fn exclude_every_discovered_identity_in_a_new_host_and_session() {
    let observed = serde_json::to_value(trusted_defaults().await).unwrap();
    let ids: Vec<_> = observed
        .as_object()
        .unwrap()
        .values()
        .map(|app| app["identifier"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        !ids.is_empty(),
        "this probe needs at least one installed app"
    );
    let protected = CuaDriver::create_with_excluded_apps(ExcludedAppsPolicy {
        exclude_bundle_ids: ids.clone(),
        ..Default::default()
    })
    .unwrap();
    let result = serde_json::to_value(protected.default_apps().await.unwrap()).unwrap();
    for entry in result.as_object().unwrap().values() {
        assert!(!ids.iter().any(|id| entry["identifier"] == *id));
    }
    protected.shutdown().await.unwrap();
}

#[cfg(all(target_os = "linux", not(target_env = "musl")))]
#[tokio::test]
async fn xdg_defaults_through_the_embedded_sdk() {
    use cua_driver_sdk::PreferredAppSource::*;
    use std::{env, fs, os::unix::fs::PermissionsExt, process::Command};

    if env::var_os("CUA_TEST_XDG_SLEEPER").is_some() {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        return;
    }

    // Keep XDG variables local to one test process. An actual live process
    // matches the desktop entry by its kernel-reported executable name.
    if env::var_os("CUA_TEST_XDG_DEFAULTS").is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let apps = root.join("applications");
        fs::create_dir(&apps).unwrap();
        for (id, name, category) in [
            ("custom-browser", "Custom Browser", "WebBrowser"),
            ("custom-mail", "Custom Mail", "Email"),
            ("spotify", "Spotify", "Music"),
            ("ghostty", "Ghostty", "TerminalEmulator"),
            ("cursor", "Cursor", "IDE"),
            ("music", "Music", "Music"),
            ("gnome-terminal", "Terminal", "TerminalEmulator"),
            ("gnome-text-editor", "Text Editor", "TextEditor"),
        ] {
            fs::write(apps.join(format!("{id}.desktop")), format!(
                "[Desktop Entry]\nName={name}\nType=Application\nExec={id} %U\nCategories={category};\n"
            )).unwrap();
        }
        fs::write(root.join("mimeapps.list"),
            "[Default Applications]\nx-scheme-handler/https=custom-browser.desktop;\nx-scheme-handler/mailto=custom-mail.desktop;\n"
        ).unwrap();
        // Only the child sees these launchers. No host browser can be
        // started even if URL resolution regresses to xdg-open.
        for (name, body) in [
            ("gio", r#"printf '%s\n' "$@" >> "$XDG_CONFIG_HOME/opened""#),
            ("xdg-open", "exit 4"),
        ] {
            let path = root.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        // /proc/<pid>/exe resolves symlinks, and multicall utilities can
        // dispatch on argv[0]. A copy of this test runs under either name.
        let executable = env::current_exe().unwrap();
        let test = ["--exact", "xdg_defaults_through_the_embedded_sdk"];
        let player = root.join("spotify");
        fs::copy(&executable, &player).unwrap();
        let mut child = Command::new(player)
            .args(test)
            .env("CUA_TEST_XDG_SLEEPER", "1")
            .spawn()
            .unwrap();
        assert!(
            child.try_wait().unwrap().is_none(),
            "XDG test player exited before app discovery"
        );
        let result = Command::new(executable)
            .args(test)
            .arg("--nocapture")
            .env("CUA_TEST_XDG_DEFAULTS", child.id().to_string())
            .env("PATH", root)
            .env("CUA_DRIVER_RS_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root)
            .env("XDG_CONFIG_DIRS", root)
            .env("XDG_DATA_HOME", root)
            .env("XDG_DATA_DIRS", root)
            .status();
        let _ = child.kill();
        child.wait().unwrap();
        assert!(result.unwrap().success());
        return;
    }
    let driver = CuaDriver::create(None).unwrap();
    let defaults = driver.default_apps().await.unwrap();
    let web = defaults.browser.as_ref().unwrap();
    assert_eq!(
        (web.name.as_str(), web.source),
        ("Custom Browser", OsDefault)
    );
    assert_eq!(defaults.mail.as_ref().unwrap().identifier, "custom-mail");
    let music = defaults.music.as_ref().unwrap();
    assert_eq!((music.name.as_str(), music.source), ("Spotify", Running));
    assert_eq!(defaults.terminal.as_ref().unwrap().name, "Ghostty");
    assert_eq!(defaults.editor.as_ref().unwrap().name, "Cursor");
    let list = driver
        .call_tool("list_apps".into(), "{}".into())
        .await
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(&list.structured_json.unwrap()).unwrap();
    assert!(data["apps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["bundle_id"] == "custom-browser"));
    assert_eq!(
        data["default_apps"],
        serde_json::to_value(&defaults).unwrap()
    );
    assert!(list.text.contains("default_apps"));
    let root = std::path::PathBuf::from(env::var_os("XDG_CONFIG_HOME").unwrap());
    let urls = [
        "https://example.org/a?query=kept#fragment",
        "http://example.net/test",
    ];
    let args = serde_json::json!({"urls":urls}).to_string();
    let result = driver
        .call_tool("launch_app".into(), args.clone())
        .await
        .unwrap();
    assert!(!result.is_error, "{result:?}");
    let opened = root.join("opened");
    let expected = format!(
        "launch\n{}\n{}\n{}\n",
        root.join("applications/custom-browser.desktop").display(),
        urls[0],
        urls[1],
    );
    assert_eq!(fs::read_to_string(&opened).unwrap(), expected);
    driver.shutdown().await.unwrap();
    drop(driver);

    assert_eq!(trusted_defaults().await, defaults);

    // Read the same cached native evidence under a different host policy.
    let protected = CuaDriver::create_with_excluded_apps(ExcludedAppsPolicy {
        exclude_bundle_ids: vec![
            "custom-browser.desktop".into(),
            "spotify".into(),
            "ghostty".into(),
        ],
        ..Default::default()
    })
    .unwrap();
    let safe = protected.default_apps().await.unwrap();
    assert!(safe.browser.is_none());
    assert_eq!(safe.terminal.unwrap().identifier, "gnome-terminal");
    assert_eq!(safe.music.unwrap().identifier, "music");
    let refused = protected
        .call_tool("launch_app".into(), args)
        .await
        .unwrap();
    assert!(
        refused.is_error && refused.raw_json.contains("app_excluded"),
        "{refused:?}"
    );
    assert!(!refused.raw_json.contains(urls[0]));
    assert_eq!(fs::read_to_string(&opened).unwrap(), expected);
    protected.shutdown().await.unwrap();
    drop(protected);

    let by_pid = CuaDriver::create_with_excluded_apps(ExcludedAppsPolicy {
        exclude_pids: vec![env::var("CUA_TEST_XDG_DEFAULTS").unwrap().parse().unwrap()],
        ..Default::default()
    })
    .unwrap();
    let defaults = by_pid.default_apps().await.unwrap();
    assert!(defaults.music.is_none());
    assert!(defaults.browser.is_none());
    by_pid.shutdown().await.unwrap();
}
