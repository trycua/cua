// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua teleport push --sandbox` asks the Keyvault for what the command line
//! says: the browser that was named and the choices made for this delivery.
//! The Keyvault is a socket in a temp home that delivers nothing.
#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt as _;

use common::Home;
use cua_keyvault::broker::{DeliveryOptions, ImportSpec, TeleportOutcome};
use cua_keyvault::ipc::{Request, Response};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Asked = tokio::sync::mpsc::UnboundedReceiver<(ImportSpec, bool, DeliveryOptions)>;

/// A Keyvault that is set up and ready, answers each push with an empty
/// outcome, and passes on what it was asked.
fn keyvault(cua_home: &std::path::Path) -> Asked {
    let listener = tokio::net::UnixListener::bind(cua_home.join("keyvault.sock")).unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = listener.accept().await {
            while let Ok(len) = c.read_u32().await {
                let mut frame = vec![0; len as usize];
                c.read_exact(&mut frame).await.unwrap();
                let result = match serde_json::from_slice(&frame).unwrap() {
                    Request::Status => json!({
                        "version": "0", "initialized": true, "unlocked": true,
                        "disabled": false, "caller_first_party": true,
                        "caller_display": "cua", "items": 0, "pending": 0,
                    }),
                    Request::Readiness { app, .. } => {
                        json!({"provider_id": app, "app_display": app})
                    }
                    Request::ImportAndTeleport {
                        spec,
                        launch,
                        options,
                        ..
                    } => {
                        tx.send((spec, launch, options)).unwrap();
                        serde_json::to_value(TeleportOutcome::default()).unwrap()
                    }
                    other => panic!("not part of a push: {other:?}"),
                };
                let reply = serde_json::to_vec(&Response {
                    ok: true,
                    result: Some(result),
                    error: None,
                    stage: None,
                })
                .unwrap();
                c.write_u32(reply.len() as u32).await.unwrap();
                c.write_all(&reply).await.unwrap();
            }
        }
    });
    rx
}

/// A home short enough for a socket path, whose Keyvault is not signed by Cua.
fn home() -> Home {
    let mut home = Home::new();
    home.dir = tempfile::Builder::new()
        .prefix("kv")
        .tempdir_in("/tmp")
        .unwrap();
    let dir = home.dir.path().display().to_string();
    home.set("HOME", dir.clone())
        .set("USERPROFILE", dir.clone())
        .set("CUA_HOME", format!("{dir}/.cua"))
        .set("CUA_KEYVAULT_ALLOW_UNVERIFIED_DAEMON", "1")
        .set("CUA_ENV_TEST_SANDBOX", "1");
    std::fs::create_dir(home.cua_home()).unwrap();
    std::fs::set_permissions(home.cua_home(), std::fs::Permissions::from_mode(0o700)).unwrap();
    home
}

fn slack_profile(home: &Home) {
    let profile = home
        .dir
        .path()
        .join(cua_teleport::layout::electron::app_support_root(
            cua_teleport::Platform::current(),
        ))
        .join("Slack");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("Preferences"), b"{}").unwrap();
}

#[tokio::test]
async fn the_choice_to_let_the_relay_read_a_delivery_reaches_the_keyvault() {
    let home = home();
    slack_profile(&home);
    let mut asked = keyvault(&home.cua_home());
    let push = [
        "teleport",
        "push",
        "--app",
        "Slack",
        "--sandbox",
        "dev",
        "--all",
    ];
    for relay_plaintext_ack in [false, true] {
        let mut args = push.to_vec();
        if relay_plaintext_ack {
            args.push("--relay-plaintext-ack");
        }
        home.run(&args).await.ok();
        let (spec, launch, options) = asked.recv().await.unwrap();
        assert_eq!((spec.app.as_str(), launch), ("slack", true));
        assert_eq!(
            options,
            DeliveryOptions {
                close_running_app: false,
                relay_plaintext_ack,
            }
        );
    }
}

/// Edge has Chrome's provider, not Chrome's profile: a push of Edge must
/// never send Chrome's signed-in session.
#[tokio::test]
async fn a_push_of_edge_is_captured_from_edge() {
    let mut home = home();
    // The profile is a fixture in the temp home. With nothing on the PATH, an
    // Edge that runs on this computer cannot be asked for its tabs.
    let empty = home.cua_home().display().to_string();
    home.set("CUA_ENV_TEST_SANDBOX", "0").set("PATH", empty);
    let profile = home
        .dir
        .path()
        .join(cua_teleport::layout::chrome::edge_user_data_dir_for(
            cua_teleport::Platform::current(),
        ))
        .join("Default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("Preferences"), b"{}").unwrap();
    std::fs::write(profile.join("Bookmarks"), b"{}").unwrap();
    let mut asked = keyvault(&home.cua_home());
    home.run(&[
        "teleport",
        "push",
        "--app",
        "Microsoft Edge",
        "--sandbox",
        "dev",
        "--all",
    ])
    .await
    .ok();
    let (spec, _, _) = asked.recv().await.unwrap();
    assert_eq!(spec.app, "Microsoft Edge");
}
