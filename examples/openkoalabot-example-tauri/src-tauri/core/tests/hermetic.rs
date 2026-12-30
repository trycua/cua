// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The core against the in-process mock cua-spacesd on loopback
//! (`cua_spacesd_client::testing`, MIT): processes are simulated and files
//! live in memory, so nothing runs on or writes to the host. Nothing touches
//! the real home directory, an app, the keychain or `~/.cua`.
//!
//! The mock implements `TeleportService` file transfers into its in-memory
//! files (SHA-256 verified, keep-both on conflict only), so drops are checked
//! end to end here; real host-to-guest disk transfers are also covered by the
//! docker lane of the shared scenario (`examples/openkoalabot-example-scenario`).

use cua_spaces::files::{Conflict, SendFileOptions};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use openkoalabot_example_core::presence::Presence;
use openkoalabot_example_core::scenario::{Lane, run};
use openkoalabot_example_core::teleport::{ships_with_cua_spaces, teleport};
use openkoalabot_example_core::thread::{BotThread, roster};
use openkoalabot_example_core::{Core, CoreConfig, Space, files};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const TOKEN: &str = "openkoalabots-test-token";

async fn mock(features: &[&str]) -> MockServer {
    let srv = MockServer::start(MockAuth {
        token: Some(TOKEN.into()),
        ..Default::default()
    })
    .await;
    srv.state.advertise(features);
    srv
}

async fn setup(dir: &Path, features: &[&str]) -> (MockServer, Core, Space) {
    let srv = mock(features).await;
    let core = Core::new(CoreConfig::in_dir(dir.join("state"))).unwrap();
    let info = core
        .add_space(&srv.url(), Some(TOKEN.into()), Some("hermetic".into()))
        .await
        .unwrap();
    let space = core.space(&info.id).await.unwrap();
    (srv, core, space)
}

#[tokio::test]
async fn add_list_and_delete_a_direct_space() {
    let dir = tempfile::tempdir().unwrap();
    let (_d, core, space) = setup(dir.path(), &[]).await;
    let listed = core.list_spaces().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, space.id().to_string());
    assert_eq!(listed[0].name, "hermetic");
    let msg = core.delete_space(&listed[0].id).await.unwrap();
    // Added by address: only forgotten, the machine is untouched.
    assert!(msg.contains("only forgotten"), "{msg}");
    assert!(core.list_spaces().unwrap().is_empty());
}

/// Agent runs read the guest user's `$HOME` first; the mock answers that
/// probe (`printf %s "$HOME"`: `/home/cua`), so a thread attaches without
/// starting anything. Listing runs takes a shell the mock does not simulate,
/// so the roster is an error here, never an empty list. Real harness runs are
/// covered by the docker lane of the shared scenario and by
/// `cargo test -p cua-agents --test e2e_live`
/// (libs/cua/crates/cua-agents/tests/e2e/run-agents-e2e.sh).
#[tokio::test]
async fn an_agent_thread_attaches_without_starting_a_run() {
    let dir = tempfile::tempdir().unwrap();
    let (_d, _core, space) = setup(dir.path(), &[]).await;
    let thread = BotThread::new(&space, "claude-code").await.unwrap();
    assert!(thread.run_id().is_none());
    assert!(thread.transcript().is_empty());
    assert!(roster(&space).await.is_err());
}

/// A dropped file reaches the mock Space with the same bytes and SHA-256,
/// and a second drop of the same name keeps both instead of overwriting.
#[tokio::test]
async fn a_dropped_file_lands_verified_in_the_space() {
    let dir = tempfile::tempdir().unwrap();
    let (srv, _core, space) = setup(dir.path(), &[]).await;
    let p = dir.path().join("drop.bin");
    let bytes = files::xorshift_bytes(200_000, 7);
    std::fs::write(&p, &bytes).unwrap();
    let want_sha = files::sha256_file(&p).unwrap();

    let sent = files::send_verified(&space, &p, "openkoalabots")
        .await
        .unwrap();
    assert!(sent.verified);
    assert_eq!(sent.bytes, bytes.len() as u64);
    assert_eq!(sent.sha256, want_sha);
    assert_eq!(
        sent.guest_path,
        "/home/cua/Downloads/openkoalabots/drop.bin"
    );
    assert_eq!(
        srv.state.file(&sent.guest_path).as_deref(),
        Some(bytes.as_slice())
    );

    std::fs::write(&p, b"second").unwrap();
    let renamed = files::send_verified(&space, &p, "openkoalabots")
        .await
        .unwrap();
    assert!(renamed.verified);
    assert_eq!(
        renamed.guest_path,
        "/home/cua/Downloads/openkoalabots/drop (1).bin"
    );
    assert_eq!(
        srv.state.file(&sent.guest_path).as_deref(),
        Some(bytes.as_slice())
    );
    assert_eq!(
        srv.state.file(&renamed.guest_path).as_deref(),
        Some(b"second".as_slice())
    );
}

/// A drop the Space cannot receive is an error, never a "delivered".
#[tokio::test]
async fn a_dropped_file_the_space_cannot_receive_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (srv, _core, space) = setup(dir.path(), &[]).await;

    let missing = dir.path().join("missing.bin");
    assert!(
        files::send_verified(&space, &missing, "openkoalabots")
            .await
            .is_err()
    );

    let existing = "/home/cua/Downloads/openkoalabots/drop.bin";
    srv.state.put_file(existing, b"keep".to_vec());
    let p = dir.path().join("drop.bin");
    std::fs::write(&p, b"overwrite").unwrap();
    let e = space
        .send_file(
            &p,
            SendFileOptions {
                subdir: "openkoalabots".into(),
                conflict: Conflict::Overwrite,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("only keep both"), "{e}");
    assert_eq!(
        srv.state.file(existing).as_deref(),
        Some(b"keep".as_slice())
    );
}

/// Session teleport ships with Cua Spaces: this in-process MIT runtime has
/// no teleport extension, so the call is refused with `HostCapabilityMissing`
/// before the approver sees anything, and nothing moves.
#[tokio::test]
async fn teleport_says_it_ships_with_cua_spaces() {
    let dir = tempfile::tempdir().unwrap();
    let (_d, core, space) = setup(dir.path(), &[]).await;
    let mut asked = false;
    let e = teleport(&core, &space, "firefox", Some("full"), |_| {
        asked = true;
        None
    })
    .await
    .unwrap_err();
    assert!(!asked, "no manifest reached the approver");
    assert!(ships_with_cua_spaces(&e), "{e:?}");
    assert!(
        e.to_string()
            .contains("ships with Cua Spaces (source-available"),
        "{e}"
    );
}

#[tokio::test]
async fn presence_sees_a_second_client_join_move_and_leave() {
    let dir = tempfile::tempdir().unwrap();
    let (d, _core, space) = setup(dir.path(), &["presence"]).await;
    assert!(space.supports("presence"));
    let core_b = Core::new(CoreConfig::in_dir(dir.path().join("b"))).unwrap();
    let info = core_b
        .add_space(&d.url(), Some(TOKEN.into()), None)
        .await
        .unwrap();
    let space_b = core_b.space(&info.id).await.unwrap();
    let t = Duration::from_secs(10);
    let mut a = Presence::join(&space, "op", "Operator", false, t)
        .await
        .unwrap();
    let b = Presence::join(&space_b, "koala", "Koala", true, t)
        .await
        .unwrap();
    let bid = b.me().participant_id.clone();
    a.wait_for(t, 50, |e| matches!(e, cua_spaces::presence::PresenceEvent::Joined { participant } if participant.participant_id == bid))
        .await
        .unwrap();
    assert!(
        a.avatars()
            .iter()
            .any(|x| x.participant_id == bid && x.agent)
    );
    b.move_cursor(0.5, 0.25).await.unwrap();
    a.wait_for(t, 50, |e| matches!(e, cua_spaces::presence::PresenceEvent::CursorMoved { participant_id, .. } if *participant_id == bid))
        .await
        .unwrap();
    assert_eq!(
        a.avatars()
            .iter()
            .find(|x| x.participant_id == bid)
            .unwrap()
            .cursor,
        Some((0.5, 0.25))
    );
    b.leave().await.unwrap();
    a.wait_for(t, 50, |e| matches!(e, cua_spaces::presence::PresenceEvent::Left { participant_id, .. } if *participant_id == bid))
        .await
        .unwrap();
    assert_eq!(a.avatars().len(), 1, "only me");
    a.leave().await.unwrap();
}

#[tokio::test]
async fn the_desktop_stream_is_capability_gated() {
    let dir = tempfile::tempdir().unwrap();
    let (_d, _core, space) = setup(dir.path(), &[]).await;
    assert!(!space.supports("desktop_stream"));
    let e = openkoalabot_example_core::stream::open_ticket(&space, 5, 800)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("desktop_stream"), "{e}");
}

#[tokio::test]
async fn window_pip_streams_are_capability_gated() {
    let dir = tempfile::tempdir().unwrap();
    let (_d, _core, space) = setup(dir.path(), &[]).await;
    use openkoalabot_example_core::stream;
    let e = stream::open_window_ticket(&space, "", 5, 800)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("window id"), "{e}");
    assert!(!space.supports("window_stream"));
    assert!(stream::windows(&space).await.unwrap().is_empty());
    let e = stream::open_window_ticket(&space, "target-1", 5, 800)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("window_stream"), "{e}");
}

/// The whole shared scenario through this runner, on the fixture lane
/// against the mock. The mock stores the dropped file in memory (a script
/// handler answers `guestSha256Command` with the SHA-256 of those stored
/// bytes), teleport skips (it ships with Cua Spaces), and `delete` still runs.
#[tokio::test]
async fn the_shared_scenario_runs_against_the_mock() {
    let srv = mock(&[]).await;
    *srv.state.script_handler.lock().unwrap() = Some(Arc::new(|state, line| {
        let rest = line
            .strip_prefix("(sha256sum '")
            .or_else(|| line.strip_prefix("sha256sum '"))?;
        let (path, _) = rest.split_once('\'')?;
        match state.file(path) {
            Some(bytes) => {
                let digest = hex::encode(Sha256::digest(&bytes));
                Some((0, format!("{digest}\n").into_bytes(), vec![]))
            }
            None => Some((
                1,
                vec![],
                format!("sha256sum: {path}: No such file or directory\n").into_bytes(),
            )),
        }
    }));
    let spec_dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../openkoalabot-example-scenario");
    let spec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(spec_dir.join("scenario.json")).unwrap())
            .unwrap();
    let r = run(
        &spec,
        &spec_dir,
        Lane {
            name: "fixture".into(),
            url: Some(srv.url()),
            token: Some(TOKEN.into()),
            import_root: "/home/mock".into(),
            cloud_image: None,
        },
    )
    .await
    .unwrap();
    let summary: Vec<_> = r
        .steps
        .iter()
        .map(|s| format!("{}={} ({})", s.id, s.status, s.detail))
        .collect();
    let step = |id: &str| r.steps.iter().find(|s| s.id == id).unwrap();
    for (id, status) in [
        ("space", "pass"),
        ("stream", "skip"),
        // The shared step's fake CLI cannot drive an ACP run: see
        // `an_agent_thread_attaches_without_a_model`.
        ("agent", "skip"),
        ("file", "pass"),
        ("teleport", "skip"),
        ("presence", "skip"),
        ("delete", "pass"),
    ] {
        assert_eq!(step(id).status, status, "{id}: {summary:#?}");
    }
    assert!(
        step("file").detail.contains("matched by the guest"),
        "{summary:#?}"
    );
    assert!(
        step("teleport").detail.contains("ships with Cua Spaces"),
        "{summary:#?}"
    );
    assert!(
        r.ok,
        "every unskipped step passes against the mock: {summary:#?}"
    );
}
