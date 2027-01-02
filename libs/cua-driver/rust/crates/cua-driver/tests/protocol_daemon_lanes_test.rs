// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Exercise the production peer checks and versioned upgrade without
//! capturing a desktop or delivering input.

use cua_driver_core::ipc::{
    lanes::{self, Client, Message, Surface},
    ConnectPolicy, LocalIpcStream,
};
use cua_driver_testkit::DaemonDriver;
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

#[test]
fn default_and_foreground_grants_keep_the_released_wire_shape() {
    for foreground in [false, true] {
        let grant = lanes::LiveGrant {
            foreground,
            ..Default::default()
        };
        assert_eq!(json!(grant), json!({"pid":null,"foreground":foreground}));
        assert_eq!(
            json!(Surface::Live(grant)),
            json!({"kind":"live","pid":null,"foreground":foreground})
        );
    }
}

#[tokio::test]
async fn reject_bad_grants_before_handoff_and_mint_distinct_session_ids() {
    let driver = DaemonDriver::spawn_with_binary(env!("CARGO_BIN_EXE_cua-driver")).unwrap();
    let path = driver.socket();
    let live = json!({"version":1,"surface":{"kind":"live","foreground":false}});
    for req in [
        json!({"method":"session_begin","args":live,"session_id":"forged"}),
        json!({"method":"session_begin","args":{"version":2,"surface":live["surface"]}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"live","pid":"invalid","foreground":false}}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"live","foreground":false,"trusted":true}}}),
        // The registry of primitives is not an agent surface.
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"tools","text_only":false}}}),
        json!({"method":"session_begin","args":{"version":1,"surface":{"kind":"cli"}}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"session","name":" "}}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"live","foreground":false,"image":{"quality":96}}}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"live","foreground":false,"image":{"format":"gif"}}}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"live","foreground":false,"allow_foreground":"true"}}}),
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
    let mut live = Client::connect(path, Surface::Live(Default::default()))
        .await
        .unwrap();
    let named = Surface::Session {
        name: "lanes".into(),
        grant: Default::default(),
    };
    let mut named = Client::connect(path, named).await.unwrap();
    assert!(live.frames.is_some() && named.frames.is_some());
    assert_ne!(live.session, named.session);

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

    // The ledger and protocol era are local to the other connection.
    for (id, method) in [(1, "ping"), (2, "initialize"), (3, "desktop/watch")] {
        lanes::send(&mut named.writer, &request(id, method))
            .await
            .unwrap();
    }
    assert_eq!(reply(&mut named, 1).await["error"]["code"], -32602);
    assert!(reply(&mut named, 2).await["result"]["serverInfo"].is_object());
    assert_eq!(reply(&mut named, 3).await["result"]["watching"], true);
    let mut command = request(4, "tools/call");
    command["params"] = json!({"name":"get_config","arguments":{}});
    lanes::send(&mut named.writer, &command).await.unwrap();
    let refused = reply(&mut named, 4).await;
    assert_eq!(refused["error"]["message"], "unknown tool", "{refused}");
}

/// What a client asks for never adds to what the host allows.
#[tokio::test]
async fn a_client_cannot_widen_the_daemon_policy() {
    let directory = tempfile::tempdir().unwrap();
    let policy = directory.path().join("policy.yaml");
    std::fs::write(
        &policy,
        "desktop: false\nforeground: false\ndisabled_tools: [browser_cdp]\n",
    )
    .unwrap();
    let env = [("CUA_DRIVER_POLICY_FILE", policy.to_str().unwrap())];
    let driver = DaemonDriver::spawn_with_env(&env).unwrap();
    let grant = lanes::LiveGrant {
        foreground: true,
        allow_foreground: true,
        desktop: true,
        ..Default::default()
    };
    for surface in [
        Surface::Live(grant),
        Surface::Session {
            name: "wide".into(),
            grant,
        },
    ] {
        let mut client = Client::connect(driver.socket(), surface).await.unwrap();
        for (id, method) in [(1, "initialize"), (2, "tools/list")] {
            lanes::send(&mut client.writer, &request(id, method))
                .await
                .unwrap();
        }
        assert!(reply(&mut client, 1).await["result"].is_object());
        let list = reply(&mut client, 2).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|tool| &tool["name"]).collect();
        assert_eq!(names, ["apps", "computer"]);
        for (id, name) in [(3, "browser"), (4, "browser_cdp"), (5, "click")] {
            let mut command = request(id, "tools/call");
            command["params"] = json!({"name":name,"arguments":{
                "_session_id":"forged", "_transport_session_id":"forged"
            }});
            lanes::send(&mut client.writer, &command).await.unwrap();
            let refused = reply(&mut client, id).await;
            assert_eq!(refused["error"]["code"], -32602, "{name}: {refused}");
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn disconnect_releases_the_daemon_mapping_before_the_next_call() {
    let driver = DaemonDriver::spawn_with_binary(env!("CARGO_BIN_EXE_cua-driver")).unwrap();
    let socket = driver.socket().to_owned();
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
        let client = Client::connect(driver.socket(), Surface::Live(Default::default()))
            .await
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

#[tokio::test]
async fn the_browser_tool_never_exposes_its_own_primitives() {
    let driver = DaemonDriver::spawn_with_binary(env!("CARGO_BIN_EXE_cua-driver")).unwrap();
    let mut client = Client::connect(
        driver.socket(),
        Surface::Live(lanes::LiveGrant {
            allow_foreground: true,
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    for (id, method) in [(1, "initialize"), (2, "tools/list")] {
        lanes::send(&mut client.writer, &request(id, method))
            .await
            .unwrap();
    }
    assert!(reply(&mut client, 1).await["result"].is_object());
    let list = reply(&mut client, 2).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["apps", "computer", "browser"]
    );
    assert_eq!(
        tools[0]["inputSchema"]["properties"]["focus"]["type"],
        "boolean"
    );
    let properties = &tools[2]["inputSchema"]["properties"];
    assert!(properties.get("script").is_none());
    assert_eq!(properties["steps"]["type"], "array");
    // The tool dispatches its own CDP calls. It must not expose raw target and
    // session routing or the old scripting API.
    for (id, name, args) in [
        (3, "browser", json!({"script":"return 42"})),
        (4, "browser_cdp", json!({"method":"Page.reload"})),
        (5, "get_browser_state", json!({})),
        (6, "browser", json!({"steps":[{"sleep_ms":100}]})),
    ] {
        let mut command = request(id, "tools/call");
        command["params"] = json!({"name":name,"arguments":args});
        lanes::send(&mut client.writer, &command).await.unwrap();
        let result = reply(&mut client, id).await;
        assert_eq!(result["error"]["code"], -32602, "{result}");
    }
}
