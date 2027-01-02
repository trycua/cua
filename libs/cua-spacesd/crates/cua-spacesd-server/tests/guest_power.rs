// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `Shutdown(GUEST_POWEROFF / GUEST_REBOOT)`: the process exits as soon as
//! `Server::serve` returns, so the guest must have been powered off by then.
//! The power command here is a recorder; no test runs the real one.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cua_proto::env::v1::*;
use cua_spacesd_client::{ConnectOptions, SpacesdClient, TransportPreference};
use cua_spacesd_server::{ServerBuilder, ServerConfig, ServerContext};

/// Asks a fresh server for `mode` with a one second grace period and waits for
/// `serve` to return: the power commands that had run by then, and how long it
/// took. `busy` leaves a managed process running throughout.
async fn shut_down(mode: ShutdownMode, busy: bool) -> (Vec<ShutdownMode>, Duration) {
    let data = tempfile::tempdir().unwrap();
    let config = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        data_dir: data.path().to_path_buf(),
        allow_guest_power: true,
        ..ServerConfig::default()
    };
    let ctx = ServerContext::new(config, Some("t0ken".into()));
    let ran = Arc::new(Mutex::new(Vec::new()));
    let record = ran.clone();
    let server = ServerBuilder::new(ctx.clone())
        .power_command(Box::new(move |mode| {
            let record = record.clone();
            Box::pin(async move { record.lock().unwrap().push(mode) })
        }))
        .build();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let serving = tokio::spawn(server.serve(listener));
    let client = SpacesdClient::connect(
        ConnectOptions::parse(&url)
            .unwrap()
            .transport(TransportPreference::Native)
            .probe(false)
            .token("t0ken"),
    )
    .await
    .unwrap();
    ctx.managed_processes()
        .store(u32::from(busy), Ordering::SeqCst);
    let asked = Instant::now();
    client
        .system()
        .shutdown(ShutdownRequest {
            mode: mode as i32,
            grace_period: Some(cua_proto::wkt::Duration {
                seconds: 1,
                nanos: 0,
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), serving)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();
    let ran = ran.lock().unwrap().clone();
    (ran, asked.elapsed())
}

#[tokio::test]
async fn the_guest_goes_down_before_the_server_returns() {
    for mode in [ShutdownMode::GuestPoweroff, ShutdownMode::GuestReboot] {
        assert_eq!(shut_down(mode, false).await.0, [mode]);
    }
}

#[tokio::test]
async fn managed_processes_get_the_grace_period_first() {
    let mode = ShutdownMode::GuestPoweroff;
    let (ran, took) = shut_down(mode, true).await;
    assert_eq!(ran, [mode]);
    assert!(took >= Duration::from_secs(1), "{took:?}");
}

#[tokio::test]
async fn stopping_only_the_driver_leaves_the_guest_up() {
    assert!(shut_down(ShutdownMode::DriverExit, false)
        .await
        .0
        .is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_the_driver_stops_its_services() {
    let data = tempfile::tempdir().unwrap();
    let config = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        data_dir: data.path().to_path_buf(),
        allow_guest_power: true,
        ..ServerConfig::default()
    };
    let ctx = ServerContext::new(config, Some("t0ken".into()));
    let server = ServerBuilder::new(ctx.clone()).build();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let serving = tokio::spawn(server.serve(listener));
    let client = SpacesdClient::connect(
        ConnectOptions::parse(&url)
            .unwrap()
            .transport(TransportPreference::Native)
            .probe(false)
            .token("t0ken"),
    )
    .await
    .unwrap();
    let pidfile = data.path().join("web.pid");
    client
        .process()
        .put_service(PutServiceRequest {
            spec: Some(ServiceSpec {
                name: "web".into(),
                config: Some(ProcessConfig {
                    command: "sh".into(),
                    args: vec![
                        "-c".into(),
                        "echo $$ > \"$1\"; exec sleep 600".into(),
                        "web".into(),
                        pidfile.display().to_string(),
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let pid = loop {
        if let Some(pid) = std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "service did not start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "service {pid} not running"
    );
    client
        .system()
        .shutdown(ShutdownRequest {
            mode: ShutdownMode::DriverExit as i32,
            grace_period: Some(cua_proto::wkt::Duration {
                seconds: 1,
                nanos: 0,
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), serving)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "service process {pid} survived shutdown"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
