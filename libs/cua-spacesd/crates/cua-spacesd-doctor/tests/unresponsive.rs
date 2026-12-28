// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the doctor does when the service stops answering, or answers with
//! something hostile, half way through: the run still ends, undoes what it
//! started, and its report holds no secret. In-process core, loopback only.

use std::net::SocketAddr;
use std::time::Duration;

use cua_spacesd_client::diagnose::{Effects, Report, Status};
use cua_spacesd_client::testing::{Fault, FaultProxy};
use cua_spacesd_client::{pb, SpacesdClient};
use cua_spacesd_doctor::Options;
use cua_spacesd_server::{ServerBuilder, ServerConfig, ServerContext};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const TOKEN: &str = "doctor-test-token";

async fn start() -> (SocketAddr, tempfile::TempDir) {
    std::env::set_var("CUA_ENV_TEST_SANDBOX", "1");
    let dir = tempfile::tempdir().unwrap();
    let config = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        data_dir: dir.path().join("data"),
        downloads_dir: Some(dir.path().join("downloads")),
        teleport_home: Some(dir.path().join("home")),
        media_quic_port: 0,
        // Effectful checks run only in a sandbox; the ones selected here
        // stay on loopback.
        runtime_override: Some("container".into()),
        ..ServerConfig::default()
    };
    let ctx = ServerContext::new(config, Some(TOKEN.into()));
    let addr = cua_spacesd_server::spawn_local(ServerBuilder::new(ctx).build())
        .await
        .unwrap();
    (addr, dir)
}

fn options(dir: &tempfile::TempDir, only: &[&str], timeout: Duration) -> Options {
    Options {
        manifest_path: Some(dir.path().join("none.json")),
        only: only.iter().map(|s| (*s).to_owned()).collect(),
        timeout: Some(timeout),
        ..Options::default()
    }
}

fn check<'a>(report: &'a Report, id: &str) -> &'a cua_spacesd_client::diagnose::Check {
    let found = report.checks.iter().find(|c| c.id == id);
    found.unwrap_or_else(|| panic!("no {id}: {}", report.to_human()))
}

/// The service goes silent once `after` was reported; the run must still end.
async fn ends_after(after: &'static str, only: &[&str]) -> Report {
    let (addr, dir) = start().await;
    let proxy = FaultProxy::start(addr).await;
    let url = proxy.url();
    let (sender, mut events) = tokio::sync::mpsc::channel::<pb::DiagnoseResponse>(1);
    let watcher = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if let Some(pb::diagnose_response::Event::Check(c)) = event.event {
                if c.id == after {
                    proxy.set(Fault::Blackhole);
                }
            }
        }
        proxy
    });
    let options = options(&dir, only, Duration::from_secs(4));
    let run = cua_spacesd_doctor::diagnose(&url, Some(TOKEN.into()), options, Some(sender));
    let report = tokio::time::timeout(Duration::from_secs(50), run)
        .await
        .expect("the run ends although the service does not answer");
    let _ = watcher.await;
    report
}

#[tokio::test]
async fn a_silent_service_ends_the_run_in_the_files_group() {
    let report = ends_after(
        "meta.protocol_revision",
        &["meta.protocol_revision", "files"],
    )
    .await;
    let files = check(&report, "files.roundtrip");
    assert_eq!(files.status, Status::Fail, "{}", files.message);
}

#[tokio::test]
async fn a_silent_service_does_not_hang_the_report() {
    // Only the fidelity block is left to fill in.
    let report = ends_after("meta.protocol_revision", &["meta.protocol_revision"]).await;
    assert_eq!(report.checks.len(), 1);
}

#[tokio::test]
async fn a_service_that_never_answers_is_reported() {
    let (addr, dir) = start().await;
    let proxy = FaultProxy::start(addr).await;
    let client = SpacesdClient::connect_url(&proxy.url(), Some(TOKEN.into()))
        .await
        .unwrap();
    proxy.set(Fault::Blackhole);
    let options = options(&dir, &["meta"], Duration::from_secs(2));
    let run = cua_spacesd_doctor::run(client, Some(TOKEN.into()), options, None);
    let report = tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("the run ends");
    let c = check(&report, "meta.spacesd.reachable");
    assert_eq!(c.status, Status::Fail, "{}", c.message);
}

/// Forwards everything except `/hotspot` WebSocket upgrades, which it leaves
/// unanswered.
async fn stall_hotspot_sockets(upstream: SocketAddr) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = vec![0u8; 16 * 1024];
                let n = client.read(&mut head).await.unwrap_or(0);
                if head[..n].starts_with(b"GET /hotspot") {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    return;
                }
                let mut server = tokio::net::TcpStream::connect(upstream).await.unwrap();
                server.write_all(&head[..n]).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn a_check_cut_short_stops_the_hotspot_it_started() {
    let (addr, dir) = start().await;
    let proxy = stall_hotspot_sockets(addr).await;
    let mut options = options(&dir, &["hotspot.egress"], Duration::from_secs(4));
    options.effects = Effects::VirtualOnly;
    let url = format!("http://{proxy}");
    let report = cua_spacesd_doctor::diagnose(&url, Some(TOKEN.into()), options, None).await;
    // A warning at most: no manifest claims the hotspot here.
    let c = check(&report, "hotspot.egress");
    assert!(c.message.contains("timed out"), "{}", c.message);
    let client = SpacesdClient::connect_url(&format!("http://{addr}"), Some(TOKEN.into()))
        .await
        .unwrap();
    let status = client
        .tunnel()
        .get_hotspot_status(pb::GetHotspotStatusRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        status.state,
        pb::HotspotState::Stopped as i32,
        "the doctor left its hotspot running: {status:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_token_a_program_prints_is_not_in_the_report() {
    use std::os::unix::fs::PermissionsExt as _;
    let (addr, dir) = start().await;
    let exe = dir.path().join("cua-spacesd");
    std::fs::write(
        &exe,
        format!("#!/bin/sh\necho 'bad token {TOKEN}' >&2\nexit 1\n"),
    )
    .unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut options = options(&dir, &["meta.print_config"], Duration::from_secs(30));
    options.spacesd_exe = Some(exe);
    let url = format!("http://{addr}");
    let (sender, mut events) = tokio::sync::mpsc::channel(64);
    let report =
        cua_spacesd_doctor::diagnose(&url, Some(TOKEN.into()), options, Some(sender)).await;
    let c = check(&report, "meta.print_config");
    assert!(c.message.contains("bad token"), "{}", c.message);
    assert!(!format!("{report:?}").contains(TOKEN), "{}", c.message);
    while let Some(event) = events.recv().await {
        assert!(!format!("{event:?}").contains(TOKEN), "{event:?}");
    }
}

#[tokio::test]
async fn out_of_range_options_do_not_crash_the_run() {
    let (addr, dir) = start().await;
    let mut options = Options::from_pb(&pb::DiagnoseOptions {
        only: vec!["meta.protocol_revision".into()],
        timeout: Some(pbjson_types::Duration {
            seconds: i64::MAX,
            nanos: 0,
        }),
        host_time: Some(pbjson_types::Timestamp {
            seconds: i64::MAX,
            nanos: i32::MAX,
        }),
        ..Default::default()
    });
    options.manifest_path = Some(dir.path().join("none.json"));
    let url = format!("http://{addr}");
    let report = cua_spacesd_doctor::diagnose(&url, Some(TOKEN.into()), options, None).await;
    let c = check(&report, "meta.protocol_revision");
    assert_eq!(c.status, Status::Pass, "{}", c.message);
}
