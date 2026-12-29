// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `Space::teleport` hands the choices made in the review to the Keyvault,
//! which makes the delivery, whether the app is captured now or saved items
//! are sent.
//!
//! Host-safe: the Keyvault is a socket in a temp home that delivers nothing,
//! the Space is a mock and the app provider acts on a `FakeHost`.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use cua_keyvault::broker::{DeliveryOptions, TeleportOutcome};
use cua_keyvault::ipc::{Request, Response};
use cua_spaces::Spaces;
use cua_spaces_ext::teleport::{
    AppSessions, ImportOptions, SpaceTeleport as _, TeleportScope, TeleportSelection,
};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use cua_teleport::{ExportRegistry, FakeHost};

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

#[tokio::test]
async fn the_reviews_choices_reach_the_keyvault() {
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
    let host = Arc::new(FakeHost::new().with_home(user.path()));
    let sessions = Arc::new(AppSessions::from_registry(
        ExportRegistry::with_builtin_host(host),
    ));

    let mock = MockServer::start(MockAuth::default()).await;
    mock.state.advertise(&["teleport.slack"]);
    let spaces = Spaces::builder()
        .home(home.path().join("spaces"))
        .operator_display(Arc::new(cua_spaces::operator::NoDisplay))
        .build();
    let id = spaces.add(&mock.url(), None, None).await.unwrap().id;
    let space = spaces.space(&id).await.unwrap();
    let approval = sessions
        .manifest("slack", TeleportScope::Full)
        .unwrap()
        .approving(
            &space.id().to_string(),
            &["electron/Preferences".into()],
            false,
        )
        .unwrap();

    let saved = TeleportSelection {
        from_vault: Some(vec!["item".into()]),
        ..Default::default()
    };
    for (close_running_app, relay_plaintext_ack) in [(false, false), (true, false), (false, true)] {
        for selection in [&TeleportSelection::default(), &saved] {
            let options = ImportOptions {
                close_running_app,
                relay_plaintext_ack,
                ..Default::default()
            };
            space
                .teleport_selected(sessions.clone(), &approval, options, selection, &mut |_| {})
                .await
                .unwrap();
            assert_eq!(
                keyvault.recv().await.unwrap(),
                DeliveryOptions {
                    close_running_app,
                    relay_plaintext_ack,
                },
                "{selection:?}"
            );
        }
    }
}
