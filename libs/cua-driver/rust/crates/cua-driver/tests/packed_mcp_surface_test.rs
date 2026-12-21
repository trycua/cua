// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver mcp` packs the canonical registry into `apps`, `computer` and
//! the capability-gated browser sandbox and recording router. `--legacy-mcp`
//! lists the registry itself, and `--pid` serves `computer` alone. Only
//! ignored desktop tests list windows or send input.

use cua_driver_testkit::RawDriver;
use serde_json::{json, Value};

const MODERN: &str = r#"{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;

struct Client {
    driver: RawDriver,
    next: u64,
}

impl Client {
    fn start(args: &[&str]) -> Option<Self> {
        let mut client = Self {
            driver: RawDriver::spawn_mcp(args)?,
            next: 0,
        };
        let reply = client.request(
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"packed-surface-test","version":"0"}}),
        );
        assert_eq!(reply["result"]["serverInfo"]["name"], "cua-driver");
        Some(client)
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        self.driver
            .send(&json!({"jsonrpc":"2.0","id":self.next,"method":method,"params":params}));
        let reply = self.driver.recv();
        assert_eq!(reply["id"], self.next, "{reply}");
        reply
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
    }

    fn tools(&mut self) -> Vec<Value> {
        let reply = self.request("tools/list", json!({}));
        reply["result"]["tools"]
            .as_array()
            .expect("tool list")
            .clone()
    }
}

fn names(tools: &[Value]) -> Vec<&str> {
    tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect()
}

fn text(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
}

fn refusal(reply: &Value) -> (i64, &str) {
    (
        reply["error"]["code"].as_i64().unwrap_or_default(),
        reply["error"]["message"].as_str().unwrap_or_default(),
    )
}

#[test]
fn packed_mcp_routes_exactly_the_listed_registry() {
    let Some(mut legacy) = Client::start(&["--direct", "--legacy-mcp"]) else {
        return;
    };
    let Some(mut packed) = Client::start(&["--direct"]) else {
        return;
    };
    let registry = legacy.tools();
    assert!(names(&registry).contains(&"list_windows"));
    assert!(!names(&registry).contains(&"computer"));

    let tools = packed.tools();
    let listed = names(&tools);
    assert_eq!(listed[..2], ["apps", "computer"], "{listed:?}");
    let has = |tool: &Value, family: &str| {
        tool["capabilities"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|cap| cap.starts_with(family))
    };
    let mut expected = vec!["apps", "computer"];
    if registry
        .iter()
        .any(|t| has(t, "browser.") || has(t, "page."))
    {
        expected.push("browser");
        let browser = &tools[2];
        assert_eq!(browser["inputSchema"]["additionalProperties"], false);
        assert_eq!(
            browser["inputSchema"]["properties"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            browser["inputSchema"]["properties"]["script"]["type"],
            "string"
        );
        let schema = jsonschema::validator_for(&browser["inputSchema"]).unwrap();
        assert!(schema.is_valid(&json!({})));
        assert!(schema.is_valid(&json!({"script":"return browser.list()"})));
        for bad in [
            json!({"action":"get_browser_state","arguments":{}}),
            json!({"script":null}),
            json!({"script":""}),
            json!({"script":42}),
            json!({"script":"return 1","session":"other"}),
        ] {
            assert!(!schema.is_valid(&bad));
            let reply = packed.call("browser", bad);
            assert_eq!(refusal(&reply).0, -32602);
            assert!(refusal(&reply)
                .1
                .starts_with("Invalid browser request, nothing sent"));
        }
    }
    let recording = registry
        .iter()
        .filter(|t| has(t, "recording."))
        .filter_map(|t| t["name"].as_str())
        .collect::<Vec<_>>();
    if !recording.is_empty() {
        let schema = &tools[expected.len()]["inputSchema"];
        assert_eq!(schema["properties"]["action"]["enum"], json!(recording));
        assert_eq!(schema["required"], json!(["action"]));
        assert_eq!(schema["additionalProperties"], false);
        expected.push("recording");
    }
    if names(&registry).contains(&"browser_download") && names(&registry).contains(&"run_script") {
        assert_eq!(
            tools[expected.len()]["annotations"]["destructiveHint"],
            true
        );
        expected.push("browser_download");
        for bad in [
            json!({"request":"forged"}),
            json!({"session":"x","target_id":"t","tab_id":"a","ref":"p1:0","destination_root":"/tmp"}),
        ] {
            assert_eq!(refusal(&packed.call("browser_download", bad)).0, -32602);
        }
    }
    assert_eq!(listed, expected);
    let apps = &tools[0]["inputSchema"]["properties"];
    assert_eq!(
        apps.get("launch").is_some(),
        names(&registry).contains(&"launch_app")
    );

    assert!(apps.get("focus").is_none());
    let capture = &tools[1]["inputSchema"]["properties"];
    assert_eq!(capture["format"]["enum"], json!(["png", "jpeg"]));
    assert_eq!(capture["quality"]["maximum"], 95);
    assert_eq!(capture["max_width"]["minimum"], 1);
    let reply = packed.call("apps", json!({"select":7,"focus":true}));
    assert_eq!(reply["result"]["isError"], true);
    assert!(text(&reply).contains("--foreground"));

    // The same skill resources, after the live preview.
    let skills = legacy.request("resources/list", json!({}));
    let resources = packed.request("resources/list", json!({}));
    let resources = resources["result"]["resources"].as_array().unwrap();
    assert_eq!(resources[0]["uri"], "cua://live/preview");
    assert_eq!(json!(resources[1..]), skills["result"]["resources"]);

    // Nothing is selected yet, and a Stop leaves the session usable.
    let reply = packed.call("computer", json!({}));
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(text(&reply), "No app selected. Use apps to select an app.");
    let reply = packed.call("computer", json!({"stop":true}));
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(
        text(&reply),
        "Stopped. No actions sent. Previews discarded."
    );
    let reply = packed.call("apps", json!({"select":"7"}));
    assert_eq!(refusal(&reply).0, -32602);
    assert!(refusal(&reply)
        .1
        .starts_with("Invalid apps request, nothing sent: invalid type"));
    let reply = packed.call("apps", json!({"select":7,"launch":"Notes"}));
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(text(&reply), "use either select or launch");
    assert_eq!(
        refusal(&packed.call("no_such_tool", json!({}))),
        (-32602, "unknown tool")
    );

    // A routed or unlisted registry call answers exactly as the registry
    // does, in either protocol era.
    if listed.contains(&"recording") {
        assert_eq!(
            packed.call(
                "recording",
                json!({"action":"get_recording_state","arguments":{}})
            )["result"],
            legacy.call("get_recording_state", json!({}))["result"]
        );
    }
    let modern: Value = serde_json::from_str(MODERN).unwrap();
    for (name, arguments) in [
        ("get_config", json!({})),
        ("get_config", json!([])),
        ("run_steps", json!({})),
    ] {
        for meta in [None, Some(&modern)] {
            let mut params = json!({"name":name,"arguments":arguments});
            if let Some(meta) = meta {
                params["_meta"] = meta.clone();
            }
            let expected = legacy.request("tools/call", params.clone());
            let actual = packed.request("tools/call", params);
            assert_eq!(actual.get("result"), expected.get("result"), "{name}");
            assert_eq!(actual.get("error"), expected.get("error"), "{name}");
        }
    }
}

#[test]
fn browser_scripts_are_bounded_and_have_no_native_driver_api() {
    let Some(mut client) = Client::start(&["--direct", "--foreground"]) else {
        return;
    };
    let tools = client.tools();
    assert_eq!(
        tools[0]["inputSchema"]["properties"]["focus"]["type"],
        "boolean"
    );
    let reply = client.call(
        "browser",
        json!({"script":r#"
        try { await browser.page(); } catch(e) {
            return [1+await Promise.resolve(2),e.name,typeof browser.attach,typeof cua,
                typeof __host,typeof __api,typeof process,typeof fetch];
        }
    "#}),
    );
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(
        text(&reply),
        r#"[3,"CuaError","function","undefined","undefined","undefined","undefined","undefined"]"#
    );
    for (script, reason) in [
        ("const broken = ;", "syntax"),
        ("browser.attach(1,{approved:true})", "approved"),
        (
            "browser.attach(1,{delivery_mode:'foreground'})",
            "delivery_mode",
        ),
        (
            "browser.attach(1,{profile:{mode:'isolated_new',endpoint:'x'}})",
            "endpoint",
        ),
        (
            "for(let i=0;i<101;i++)try{browser.page()}catch(e){if(i===100)throw e}",
            "call limit",
        ),
        ("return await new Promise(()=>{})", "stalled"),
    ] {
        let reply = client.call("browser", json!({"script":script}));
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(reply.to_string().contains(reason), "{reply}");
    }
    let legacy = client.call(
        "run_script",
        json!({"script":"return [typeof browser,typeof cua.call]"}),
    );
    assert_eq!(
        legacy["result"]["structuredContent"]["value"],
        json!(["undefined", "function"]),
        "{legacy}"
    );
    assert_eq!(
        refusal(&client.call("computer", json!({"script":"return 1"}))).0,
        -32602
    );
}

#[test]
fn pid_serves_only_the_live_computer_tool() {
    let pid = std::process::id().to_string();
    for args in [&["--pid", &pid][..], &["--live", "--pid", &pid][..]] {
        let Some(mut live) = Client::start(args) else {
            return;
        };
        assert_eq!(names(&live.tools()), ["computer"], "{args:?}");
        for tool in ["browser", "browser_download", "get_browser_state"] {
            assert_eq!(
                refusal(&live.call(tool, json!({}))),
                (-32602, "unknown tool")
            );
        }
        assert_eq!(
            refusal(&live.call("apps", json!({}))),
            (-32602, "unknown tool")
        );
        assert_eq!(
            refusal(&live.call("get_config", json!({}))),
            (-32602, "unknown tool")
        );
    }
}

#[cfg(unix)]
#[test]
fn daemon_packed_mcp_stream_serves_packed_surface_and_survives_client_disconnect() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let tmp = tempfile::tempdir().expect("tempdir");
    let socket = tmp.path().join("packed-daemon.sock");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let driver = env!("CARGO_BIN_EXE_cua-driver");

    let mut daemon = Command::new(driver)
        .args([
            "serve",
            "--socket",
            socket.to_str().unwrap(),
            "--no-permissions-gate",
            "--no-overlay",
        ])
        .env("HOME", &home)
        .env("CUA_DRIVER_RS_HOME", tmp.path().join("driver-home"))
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
        .env("CUA_DRIVER_RS_PERMISSIONS_GATE", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn serve");

    let deadline = Instant::now() + Duration::from_secs(15);
    let stream = loop {
        match UnixStream::connect(&socket) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                let _ = daemon.kill();
                panic!("daemon socket never came up: {e}");
            }
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);

    // Upgrade the peer-authenticated daemon socket to `packed_mcp_stream`
    // (the exact path used by default `cua-driver mcp` -> CuaDriver.app on macOS).
    writeln!(writer, r#"{{"method":"packed_mcp_stream","args":{{}}}}"#).unwrap();
    writer.flush().unwrap();
    let mut ack_line = String::new();
    reader.read_line(&mut ack_line).unwrap();
    let ack: Value = serde_json::from_str(&ack_line).expect("ack json");
    assert_eq!(ack["ok"], true, "{ack}");
    assert_eq!(ack["result"]["packed_mcp_stream"], 1, "{ack}");

    // Speak MCP initialize + tools/list + computer refusal over the upgraded stream.
    let mut send_recv = |req: Value| -> Value {
        writeln!(writer, "{req}").unwrap();
        writer.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("mcp json")
    };
    let init = send_recv(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "daemon-packed-test", "version": "0"}}
    }));
    assert_eq!(init["result"]["serverInfo"]["name"], "cua-driver", "{init}");
    let listed =
        send_recv(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}));
    let tool_names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(tool_names[..2], ["apps", "computer"], "{tool_names:?}");

    let unselected = send_recv(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "computer", "arguments": {}}
    }));
    assert!(
        text(&unselected).contains("No app is selected") || unselected["result"]["isError"] == true,
        "{unselected}"
    );

    // Disconnecting the client stream must NOT shut down the shared daemon.
    drop(writer);
    drop(reader);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "daemon exited when packed_mcp_stream client disconnected"
    );

    let stop = Command::new(driver)
        .args(["stop", "--socket", socket.to_str().unwrap()])
        .env("HOME", &home)
        .env("CUA_DRIVER_RS_HOME", tmp.path().join("driver-home"))
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
        .output()
        .expect("stop daemon");
    assert!(stop.status.success(), "{stop:?}");
    let _ = daemon.wait();
}

#[cfg(target_os = "linux")]
#[path = "packed_mcp_surface/chrome.rs"]
mod chrome;
