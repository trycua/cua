// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Exercise the production peer checks and versioned upgrade without
//! capturing a desktop or delivering input.

use cua_driver_core::ipc::{
    lanes::{self, Client, Message, Surface},
    ConnectPolicy, LocalIpcStream,
};
use cua_driver_testkit::CliDriver;
use serde_json::{json, Value};
use tokio::io::BufReader;
use tokio::time::{timeout, Duration};

async fn reply(client: &mut Client, id: u64) -> Value {
    let record = timeout(Duration::from_secs(5), client.reader.receive())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Reply(value) = record.message else {
        panic!("expected a reply")
    };
    assert_eq!(value["id"], id);
    value
}

fn request(id: u64, method: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":{}})
}

#[tokio::test]
async fn reject_bad_grants_before_handoff_and_mint_distinct_session_ids() {
    let driver = CliDriver::with_binary(env!("CARGO_BIN_EXE_cua-driver"));
    let path = driver.daemon_socket().expect("test daemon");
    let tools = json!({"version":1,"surface":{"kind":"tools","text_only":false}});
    for req in [
        json!({"method":"session_begin","args":tools,"session_id":"forged"}),
        json!({"method":"session_begin","args":{"version":2,"surface":tools["surface"]}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"live","pid":"invalid","foreground":false}}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"tools","text_only":false,"trusted":true}}}),
        json!({"method":"packed_mcp_stream","args":{"pid":"invalid"}}),
    ] {
        let mut stream = LocalIpcStream::connect(path, ConnectPolicy::REQUEST)
            .await
            .unwrap();
        lanes::send(&mut stream, &req).await.unwrap();
        let mut lines = lanes::Lines::new(BufReader::new(stream), lanes::MAX_COMMAND);
        let line = timeout(Duration::from_secs(5), lines.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(line[0], b'{', "unexpected descriptor prefix");
        let refusal: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(refusal["ok"], false, "{refusal}");
        assert!(refusal.get("result").is_none());
    }
    let mut live = Client::connect(
        path,
        Surface::Live {
            pid: None,
            foreground: false,
        },
    )
    .await
    .unwrap()
    .unwrap();
    let mut registry = Client::connect(path, Surface::Tools { text_only: true })
        .await
        .unwrap()
        .unwrap();
    assert!(live.frames.is_some() && registry.frames.is_some());
    assert_ne!(live.session, registry.session);

    for (id, method) in [
        (1, "initialize"),
        (2, "desktop/watch"),
        (3, "ping"),
        (4, "stop"),
    ] {
        lanes::send(&mut live.writer, &request(id, method))
            .await
            .unwrap();
    }
    assert!(reply(&mut live, 1).await["result"]["serverInfo"].is_object());
    assert_eq!(reply(&mut live, 2).await["result"]["watching"], true);
    assert_eq!(reply(&mut live, 3).await["result"], json!({}));
    assert_eq!(reply(&mut live, 4).await["result"]["stopped"], true);
    drop(live);

    // The ledger, protocol era and surface are local to the other connection.
    for (id, method) in [(1, "ping"), (2, "initialize"), (3, "desktop/watch")] {
        lanes::send(&mut registry.writer, &request(id, method))
            .await
            .unwrap();
    }
    assert_eq!(reply(&mut registry, 1).await["error"]["code"], -32602);
    assert!(reply(&mut registry, 2).await["result"]["serverInfo"].is_object());
    assert_eq!(reply(&mut registry, 3).await["error"]["code"], -32601);
    let mut command = request(4, "tools/call");
    command["params"] = json!({"name":"get_config","arguments":{}});
    lanes::send(&mut registry.writer, &command).await.unwrap();
    let config = reply(&mut registry, 4).await;
    assert!(
        config["result"]["structuredContent"].is_object(),
        "{config}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn disconnect_releases_the_daemon_mapping_before_the_next_call() {
    let driver = CliDriver::with_binary(env!("CARGO_BIN_EXE_cua-driver"));
    let socket = driver.daemon_socket().unwrap().to_owned();
    let pid = tokio::task::spawn_blocking(move || {
        cua_driver_core::daemon::request_daemon_metadata(&socket)
            .unwrap()
            .pid
    })
    .await
    .unwrap();
    let count = || {
        std::fs::read_to_string(format!("/proc/{pid}/maps"))
            .unwrap()
            .lines()
            .filter(|l| l.contains("memfd:cua-frames"))
            .count()
    };
    assert_eq!(count(), 0);
    for _ in 0..3 {
        let client = Client::connect(
            driver.daemon_socket().unwrap(),
            Surface::Tools { text_only: false },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(count(), 1);
        drop(client);
        timeout(Duration::from_secs(5), async {
            while count() != 0 {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("stuck frame session");
    }
}
