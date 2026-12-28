// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Tests for which window may call which app command (`capabilities/*.json`,
//! enforced by Tauri once `build.rs` declares the commands).
//! `src/native/windowAccess.test.ts` checks the same files against the
//! commands each window's page calls.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::app_commands::APP_COMMANDS;
#[cfg(not(windows))]
use crate::viewer_windows as vw;

/// Permissions each window has besides its app commands.
const PLUGIN_PERMISSIONS: &[(&str, &[&str])] = &[
    (
        "portal",
        &["core:default", "updater:default", "process:allow-restart"],
    ),
    (
        "main",
        &[
            "core:default",
            "core:window:allow-start-dragging",
            "dialog:allow-open",
        ],
    ),
    ("teleport-picker", &["core:default"]),
    ("space-*", &["core:default"]),
    ("pip-*", &["core:default"]),
    ("win-*", &["core:default"]),
    ("winone-*", &["core:default"]),
];

/// Commands (by prefix) that no stream window may call: the Keyvault, the
/// account, sharing, devices, host setup, installs, cloud and agent tools,
/// and everything that creates, changes or deletes Spaces or teleports data.
const PRIVILEGED: &[&str] = &[
    "keyvault_",
    "account_status",
    "begin_sign_in",
    "sign_out",
    "share_",
    "unshare_",
    "space_shares",
    "ack_share_",
    "teams_",
    "devices_",
    "host_",
    "onboarding_",
    "complete_onboarding",
    "reset_onboarding",
    "installer_",
    "agent_setup_",
    "agents_tool",
    "cloud_tool",
    "app_core_call",
    "drive_reveal",
    "add_space",
    "create_space",
    "delete_space",
    "remove_space",
    "set_space_power",
    "send_files_to_space",
    "start_hotspot",
    "teleport_manifest",
    "teleport_push",
    "teleport_catalog",
    "teleport_plan",
    "teleport_run",
    "teleport_choose_files",
    "set_teleport_policy",
    "list_teleportable_apps",
    "list_open_windows",
    "capture_window_thumbnail",
    "start_window_drag",
    "set_foreign_window_hidden",
    "login_item_",
    "ui_storage_set",
    "telemetry_set_enabled",
    "open_external",
];

struct Capability {
    plugins: Vec<String>,
    commands: BTreeSet<String>,
}

/// The capability files by window pattern (each file names exactly one).
fn capabilities() -> BTreeMap<String, Capability> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        let file: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert!(
            file.get("remote").is_none() && file.get("webviews").is_none(),
            "{} grants beyond its window",
            path.display()
        );
        let strings = |key: &str| -> Vec<String> {
            file[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        let [window] = strings("windows").try_into().unwrap();
        let (plugins, granted): (Vec<_>, Vec<_>) = strings("permissions")
            .into_iter()
            .partition(|p| p.contains(':'));
        let commands: BTreeSet<String> = granted
            .iter()
            .map(|p| {
                APP_COMMANDS
                    .iter()
                    .find(|c| *p == format!("allow-{}", c.replace('_', "-")))
                    .unwrap_or_else(|| panic!("{}: unknown permission {p}", path.display()))
                    .to_string()
            })
            .collect();
        assert_eq!(commands.len(), granted.len(), "{} repeats", path.display());
        let capability = Capability { plugins, commands };
        assert!(out.insert(window, capability).is_none());
    }
    out
}

/// A label the app gives a window matching each pattern.
#[cfg(not(windows))]
fn sample_labels() -> Vec<(&'static str, String)> {
    let space = "relay:ns/claim-1";
    vec![
        ("portal", crate::PORTAL_LABEL.to_string()),
        ("main", vw::MAIN_LABEL.to_string()),
        ("teleport-picker", vw::TELEPORT_PICKER_LABEL.to_string()),
        ("space-*", vw::space_window_label(space)),
        ("pip-*", vw::pip_window_label(space)),
        ("win-*", vw::window_stream_label(space)),
        ("winone-*", vw::winone_window_label_at(space, "0x1f/2", 1)),
        ("winone-*", vw::winone_window_label_at(space, "0x1f/2", 2)),
    ]
}

#[test]
fn the_declared_commands_are_the_registered_ones() {
    let source = include_str!("lib.rs");
    let (_, rest) = source.split_once("tauri::generate_handler![").unwrap();
    let (list, _) = rest.split_once("])").unwrap();
    let mut registered: Vec<&str> = list
        .lines()
        .map(|line| line.split("//").next().unwrap())
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(|path| path.rsplit("::").next().unwrap())
        .collect();
    registered.sort_unstable();
    assert_eq!(
        registered, APP_COMMANDS,
        "src/app_commands.rs must list the commands in generate_handler!, sorted"
    );
    assert!(APP_COMMANDS.windows(2).all(|w| w[0] < w[1]), "duplicate");
}

#[test]
fn every_window_has_one_capability_and_no_extra_plugin_access() {
    let found: BTreeMap<String, Vec<String>> = capabilities()
        .into_iter()
        .map(|(window, c)| (window, c.plugins))
        .collect();
    let expected: BTreeMap<String, Vec<String>> = PLUGIN_PERMISSIONS
        .iter()
        .map(|(window, p)| {
            (
                window.to_string(),
                p.iter().map(|p| p.to_string()).collect(),
            )
        })
        .collect();
    assert_eq!(found, expected);
}

#[test]
fn stream_windows_have_no_privileged_commands() {
    for prefix in PRIVILEGED {
        assert!(
            APP_COMMANDS.iter().any(|c| c.starts_with(prefix)),
            "{prefix} matches no command"
        );
    }
    let capabilities = capabilities();
    for window in ["space-*", "pip-*", "win-*", "winone-*"] {
        for command in &capabilities[window].commands {
            assert!(
                !PRIVILEGED.iter().any(|p| command.starts_with(p)),
                "{window} may call {command}"
            );
        }
    }
}

/// The permissions Tauri compiled into the app, asked the way it asks for
/// every call: exactly the granted commands pass, for local pages only.
/// Not on Windows: a test executable has no application manifest there, which
/// Tauri's runtime needs to load. The compiled permissions do not vary by OS.
#[cfg(not(windows))]
#[test]
fn the_compiled_permissions_allow_only_the_granted_commands() {
    use tauri::ipc::Origin;

    let mut context = crate::context();
    let authority = context.runtime_authority_mut();
    let capabilities = capabilities();
    let remote = Origin::Remote {
        url: "https://example.com".parse().unwrap(),
    };
    for (window, label) in sample_labels() {
        for command in APP_COMMANDS {
            assert_eq!(
                authority
                    .resolve_access(command, &label, &label, &Origin::Local)
                    .is_some(),
                capabilities[window].commands.contains(*command),
                "{label} calling {command}"
            );
            assert!(
                authority
                    .resolve_access(command, &label, &label, &remote)
                    .is_none(),
                "a remote page in {label} calling {command}"
            );
        }
    }
    for command in APP_COMMANDS {
        assert!(authority
            .resolve_access(command, "other", "other", &Origin::Local)
            .is_none());
    }
}
