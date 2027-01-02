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
    let grant = lanes::LiveGrant {
        desktop: true,
        ..Default::default()
    };
    assert_eq!(
        json!(grant),
        json!({"pid":null,"foreground":false,"desktop":true})
    );
}

/// Nothing here may send input: no connection holds both grants.
#[tokio::test]
async fn a_packed_client_needs_the_desktop_grant_for_whole_display_tools() {
    let driver = CliDriver::with_binary(env!("CARGO_BIN_EXE_cua-driver"));
    let path = driver.daemon_socket().expect("test daemon");
    let click = json!({"scope":"desktop","x":1,"y":1});
    let screen = json!({"metadata_only":"display"});
    let calls = [
        ("get_desktop_state", screen, false),
        ("click", click.clone(), true),
        ("run_steps", json!({"steps":[{"click":click}]}), true),
    ];
    for desktop in [false, true] {
        let surface = Surface::Live(lanes::LiveGrant {
            desktop,
            ..Default::default()
        });
        let mut client = Client::connect(path, surface).await.unwrap();
        lanes::send(&mut client.writer, &request(1, "initialize"))
            .await
            .unwrap();
        assert!(reply(&mut client, 1).await["result"].is_object());
        for (id, (name, args, input)) in (2..).zip(&calls) {
            let mut command = request(id, "tools/call");
            command["params"] = json!({"name":name,"arguments":args});
            lanes::send(&mut client.writer, &command).await.unwrap();
            let receipt = reply(&mut client, id).await;
            let refused = receipt.to_string().contains("was not granted");
            assert_eq!(refused, !desktop || *input, "{desktop} {name}: {receipt}");
            if refused {
                assert_eq!(receipt["result"]["isError"], true, "{receipt}");
                let text = receipt["result"]["content"][0]["text"].as_str().unwrap();
                assert!(text.contains("--desktop"), "{text}");
                assert_eq!(text.contains("--foreground"), *input, "{text}");
            }
        }
    }
}

/// A client from before `desktop` sends no such field and ignores what the
/// daemon now acknowledges. It gets no whole-display access either.
#[tokio::test]
async fn an_earlier_packed_client_gets_no_desktop_grant() {
    let driver = CliDriver::with_binary(env!("CARGO_BIN_EXE_cua-driver"));
    let path = driver.daemon_socket().expect("test daemon");
    for foreground in [false, true] {
        let stream = LocalIpcStream::connect(path, ConnectPolicy::REQUEST)
            .await
            .unwrap();
        // Reading plain bytes drops the frame descriptor, not the control data.
        let (read, mut write) = tokio::io::split(stream);
        let mut lines = lanes::Lines::new(BufReader::new(read), lanes::MAX_REPLY);
        let mut replies = Vec::new();
        for command in [
            json!({"method":"session_begin","args":{"version":1,"surface":
                {"kind":"live","pid":null,"foreground":foreground}}}),
            request(1, "initialize"),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":
                {"name":"get_desktop_state","arguments":{"metadata_only":"display"}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":
                {"name":"click","arguments":{"scope":"desktop","x":1,"y":1}}}),
        ] {
            lanes::send(&mut write, &command).await.unwrap();
            let line = timeout(Duration::from_secs(5), lines.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            replies.push(serde_json::from_slice::<Value>(&line).unwrap());
        }
        assert_eq!(replies[0]["ok"], true, "{}", replies[0]);
        assert_eq!(replies[0]["result"]["desktop_grant"], true);
        assert!(replies[1]["reply"]["result"].is_object(), "{}", replies[1]);
        for refusal in &replies[2..] {
            assert_eq!(refusal["reply"]["result"]["isError"], true, "{refusal}");
            assert!(refusal.to_string().contains("was not granted"), "{refusal}");
        }
    }
}

#[tokio::test]
async fn the_desktop_grant_cannot_widen_the_daemon_policy() {
    let directory = tempfile::tempdir().unwrap();
    let policy = directory.path().join("policy.yaml");
    std::fs::write(&policy, "allow:\n  tools: [get_config]\n").unwrap();
    let driver =
        CliDriver::with_daemon_env(&[("CUA_DRIVER_POLICY_FILE", policy.to_str().unwrap())]);
    let surface = Surface::Live(lanes::LiveGrant {
        desktop: true,
        ..Default::default()
    });
    let mut client = Client::connect(driver.daemon_socket().unwrap(), surface)
        .await
        .unwrap();
    lanes::send(&mut client.writer, &request(1, "initialize"))
        .await
        .unwrap();
    assert!(reply(&mut client, 1).await["result"].is_object());
    let mut command = request(2, "tools/call");
    command["params"] = json!({"name":"get_desktop_state","arguments":{}});
    lanes::send(&mut client.writer, &command).await.unwrap();
    let receipt = reply(&mut client, 2).await.to_string().to_lowercase();
    assert!(receipt.contains("denied"), "{receipt}");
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
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"live","foreground":false,"image":{"quality":96}}}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"live","foreground":false,"image":{"format":"gif"}}}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"live","foreground":false,"allow_foreground":"true"}}}),
        json!({"method":"session_begin","args":{"version":1,"surface":
            {"kind":"live","foreground":false,"desktop":"true"}}}),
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
    let mut registry = Client::connect(path, Surface::Tools { text_only: true })
        .await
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

#[tokio::test]
async fn a_native_client_cannot_widen_the_daemon_policy_or_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let policy = directory.path().join("policy.yaml");
    let manifest = directory.path().join("capabilities.yaml");
    std::fs::write(
        &policy,
        "allow:\n  tools: [get_config, list_windows]\ndeny:\n  tools: [list_apps]\n",
    )
    .unwrap();
    std::fs::write(
        &manifest,
        "version: 3\nallow:\n  tools: [get_config, list_apps]\ndeny:\n  tools: [list_windows]\n",
    )
    .unwrap();
    let driver = CliDriver::with_daemon_env(&[
        ("CUA_DRIVER_POLICY_FILE", policy.to_str().unwrap()),
        ("CUA_DRIVER_PERMISSION_MODE", "standard"),
        (
            "CUA_DRIVER_CAPABILITY_MANIFEST_FILE",
            manifest.to_str().unwrap(),
        ),
        ("CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED", "1"),
    ]);
    let path = driver.daemon_socket().expect("policy daemon");
    for surface in [
        Surface::Tools { text_only: false },
        Surface::Live(Default::default()),
        Surface::Cli,
    ] {
        let mut client = Client::connect(path, surface).await.unwrap();
        lanes::send(&mut client.writer, &request(1, "initialize"))
            .await
            .unwrap();
        assert!(reply(&mut client, 1).await["result"].is_object());
        if matches!(surface, Surface::Tools { .. }) {
            lanes::send(&mut client.writer, &request(2, "tools/list"))
                .await
                .unwrap();
            let list = reply(&mut client, 2).await;
            let tools = list["result"]["tools"].as_array().unwrap();
            assert!(tools.iter().any(|tool| tool["name"] == "get_config"));
            assert!(!tools.iter().any(|tool| tool["name"] == "list_apps"));
        }
        if matches!(surface, Surface::Live(_)) {
            lanes::send(&mut client.writer, &request(2, "tools/list"))
                .await
                .unwrap();
            let list = reply(&mut client, 2).await;
            assert!(list["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["name"] != "browser" && t["name"] != "browser_cdp"));
            let mut command = request(10, "tools/call");
            command["params"] = json!({"name":"browser","arguments":{}});
            lanes::send(&mut client.writer, &command).await.unwrap();
            assert_eq!(reply(&mut client, 10).await["error"]["code"], -32602);
        }
        for (id, name) in [
            (3, "get_config"),
            (4, "list_apps"),
            (5, "list_windows"),
            (6, "get_config"),
        ] {
            let mut command = request(id, "tools/call");
            command["params"] = json!({"name":name,"arguments":{
                "_session_id":"forged", "_transport_session_id":"forged"
            }});
            lanes::send(&mut client.writer, &command).await.unwrap();
            let receipt = reply(&mut client, id).await;
            let refused = receipt.get("error").is_some() || receipt["result"]["isError"] == true;
            assert_eq!(
                refused,
                name != "get_config",
                "{surface:?} {name}: {receipt}"
            );
            if refused {
                let reason = receipt.to_string().to_lowercase();
                assert!(
                    reason.contains("denied") || reason.contains("denies"),
                    "{surface:?} {name}: {receipt}"
                );
            }
        }
    }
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
async fn browser_batches_respect_the_daemons_filtered_inventory() {
    let directory = tempfile::tempdir().unwrap();
    let policy = directory.path().join("policy.yaml");
    std::fs::write(
        &policy,
        "allow:\n  tools: [get_browser_state, browser_cdp]\n",
    )
    .unwrap();
    let driver =
        CliDriver::with_daemon_env(&[("CUA_DRIVER_POLICY_FILE", policy.to_str().unwrap())]);
    let mut client = Client::connect(
        driver.daemon_socket().unwrap(),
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
    // The policy lets the packed browser dispatch its own CDP calls. It
    // must not expose raw target/session routing or the old scripting API.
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
    let mut command = request(7, "tools/call");
    command["params"] = json!({"name":"apps","arguments":{"focus":true,"select":1}});
    lanes::send(&mut client.writer, &command).await.unwrap();
    let result = reply(&mut client, 7).await;
    assert_eq!(result["result"]["isError"], true, "{result}");
    assert!(result.to_string().contains("not enabled"), "{result}");
}
