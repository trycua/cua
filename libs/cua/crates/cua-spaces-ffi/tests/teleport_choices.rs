// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `Teleport::send_through_keyvault` hands the caller's `TeleportOptions` to
//! the Keyvault, which makes the delivery.
//!
//! Host-safe: the Keyvault is a socket in a temp home that delivers nothing,
//! the sandbox is a mock and the app provider acts on a `FakeHost`.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use cua_daemon::{Runtime, RuntimeConfig, fixtures};
use cua_keyvault::broker::{DeliveryOptions, TeleportOutcome};
use cua_keyvault::ipc::{Request, Response};
use cua_sdk::{Cua, SandboxCreateOptions};
use cua_spaces_ffi::{Teleport, TeleportOptions, TeleportScope};
use cua_teleport::FakeHost;

/// A Keyvault socket at `$CUA_HOME` that delivers nothing: it answers each
/// teleport with an empty outcome and passes on the options it carried.
fn keyvault(home: &std::path::Path) -> tokio::sync::mpsc::UnboundedReceiver<DeliveryOptions> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::UnixListener::bind(home.join("keyvault.sock")).unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = listener.accept().await {
            let mut frame = vec![0; c.read_u32().await.unwrap() as usize];
            c.read_exact(&mut frame).await.unwrap();
            let options = match serde_json::from_slice(&frame).unwrap() {
                Request::Teleport { options, .. } | Request::ImportAndTeleport { options, .. } => {
                    options
                }
                other => panic!("not a teleport: {other:?}"),
            };
            tx.send(options).unwrap();
            let reply = Response {
                ok: true,
                result: Some(serde_json::to_value(TeleportOutcome::default()).unwrap()),
                error: None,
                stage: None,
            };
            let reply = serde_json::to_vec(&reply).unwrap();
            c.write_u32(reply.len() as u32).await.unwrap();
            c.write_all(&reply).await.unwrap();
        }
    });
    rx
}

/// A Cua home short enough for a socket path, with this process allowed to
/// use a Keyvault that Cua did not sign.
fn cua_home() -> tempfile::TempDir {
    let home = tempfile::Builder::new()
        .prefix("kv")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    // SAFETY: the only test of this binary sets them before anything reads
    // them.
    unsafe {
        std::env::set_var("CUA_HOME", home.path());
        std::env::set_var("CUA_KEYVAULT_ALLOW_UNVERIFIED_DAEMON", "1");
        std::env::set_var("CUA_ENV_TEST_SANDBOX", "1");
    }
    home
}

fn direct(url: &str) -> SandboxCreateOptions {
    SandboxCreateOptions {
        on: Some(format!("direct:{url}")),
        kind: None,
        runtime: None,
        image: String::new(),
        name: Some("choices".into()),
        token: None,
        os: None,
        cpus: None,
        memory_mb: None,
        ports: vec![],
        services: Default::default(),
        wait_for: vec![],
        ready_timeout_ms: None,
        env: Default::default(),
        pool: None,
        ttl_seconds: None,
        command: None,
        sidecars: vec![],
        registry_secret: None,
        build: None,
        network: None,
        overlays: vec![],
        keep_on_failure: false,
        gpu: None,
        headless: false,
        spacesd: None,
        profile: None,
        forkable: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_callers_choices_reach_the_keyvault() {
    let home = cua_home();
    let mut keyvault = keyvault(home.path());
    let user = tempfile::tempdir().unwrap();
    let profile = user
        .path()
        .join(cua_teleport::layout::electron::app_support_root(
            cua_teleport::Platform::current(),
        ))
        .join("Slack");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("Preferences"), b"{}").unwrap();
    let teleport = Teleport::with_host(Arc::new(FakeHost::new().with_home(user.path())));

    let env = fixtures::start_env(None, None).await;
    let runtime = Runtime::new(RuntimeConfig {
        state_dir: Some(home.path().join("sandboxes")),
        spaces_home: Some(home.path().join("spaces")),
        teleport_home: Some(home.path().join("spaces")),
        ..Default::default()
    })
    .unwrap();
    let sandbox = Cua::from_runtime(runtime)
        .sandboxes()
        .create(direct(&env.url))
        .await
        .unwrap();

    for (close_running_app, relay_plaintext_ack) in [(false, false), (true, false), (false, true)] {
        teleport
            .send_through_keyvault(
                sandbox.clone(),
                "Slack".into(),
                TeleportScope::Full,
                Some(vec!["electron/Preferences".into()]),
                None,
                Some(TeleportOptions {
                    close_running_app,
                    relay_plaintext_ack,
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            keyvault.recv().await.unwrap(),
            DeliveryOptions {
                close_running_app,
                relay_plaintext_ack,
            }
        );
    }
}
