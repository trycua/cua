// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver mcp` packs the canonical registry into `apps`, `computer` and
//! the capability-gated browser batch and recording router. `--legacy-mcp`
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
        if !args.contains(&"--legacy-mcp") {
            assert_clean_surface(&reply.to_string());
        }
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

fn assert_clean_surface(value: &str) {
    for stale in [
        "browser_",
        "get_browser_state",
        "browser.attach(",
        "browser.page(",
        "browser.list(",
        "page.download(",
        "snapshot_format",
    ] {
        assert!(
            !value.contains(stale),
            "stale packed browser instruction {stale}"
        );
    }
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
    assert_eq!(listed, ["apps", "computer", "browser", "recording"]);
    assert_clean_surface(&json!(tools).to_string());
    assert!(names(&registry).contains(&"browser_cdp"));
    let has = |tool: &Value, family: &str| {
        tool["capabilities"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|cap| cap.starts_with(family))
    };
    let mut expected = vec!["apps", "computer"];
    if names(&registry).contains(&"browser_cdp") {
        expected.push("browser");
        let browser = &tools[2];
        assert_eq!(browser["inputSchema"]["additionalProperties"], false);
        let props = &browser["inputSchema"]["properties"];
        let mut keys: Vec<_> = props
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "app",
                "format",
                "image",
                "max_width",
                "pid",
                "quality",
                "query",
                "steps",
                "tab"
            ]
        );
        assert_eq!(props["max_width"]["maximum"], 1920);
        for key in ["format", "quality"] {
            for bound in ["type", "enum", "minimum", "maximum"] {
                assert_eq!(
                    props[key][bound], tools[1]["inputSchema"]["properties"][key][bound],
                    "{key} {bound}"
                );
            }
        }
        let schema = jsonschema::validator_for(&browser["inputSchema"]).unwrap();
        for valid in [
            json!({}),
            json!({"pid":7,"steps":[{"eval":"document.title"}]}),
            json!({"app":"Google Chrome","query":"Save"}),
            json!({"steps":[{"cdp":"Page.reload"},{"tab":"t2"},{"eval":"document.title"}]}),
            json!({"steps":[{"cdp":"Page.navigate","params":{"url":"https://example.org/"}}],"tab":"t2","query":"Contact|Team"}),
            json!({"image":true,"format":"jpeg","quality":60,"max_width":600}),
        ] {
            assert!(schema.is_valid(&valid), "{valid}");
        }
        for bad in [
            json!({"pid":0}),
            json!({"pid":-1}),
            json!({"pid":1.5}),
            json!({"pid":"7"}),
            json!({"pid":4294967296_u64}),
            json!({"app":""}),
            json!({"app":7}),
            json!({"action":"get_browser_state","arguments":{}}),
            json!({"script":"return 1"}),
            json!({"steps":null}),
            json!({"steps":[]}),
            json!({"steps":vec![json!({"eval":"1"});21]}),
            json!({"steps":[{"eval":""}]}),
            json!({"steps":[{"sleep_ms":100}]}),
            json!({"steps":[{"cdp":"Page.reload","params":42}]}),
            json!({"steps":[{"eval":"x", "tab":"t2"}]}),
            json!({"steps":[{"eval":"1"}],"session":"other"}),
            json!({"tab":""}),
            json!({"query":"x".repeat(257)}),
            json!({"image":"yes"}),
            json!({"image":true,"format":"jpeg","quality":96}),
            json!({"image":true,"max_width":0}),
            json!({"approved":true}),
        ] {
            assert!(!schema.is_valid(&bad), "{bad}");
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
    let modern: Value = serde_json::from_str(MODERN).unwrap();
    for name in names(&registry)
        .into_iter()
        .filter(|name| name.starts_with("browser_") || *name == "get_browser_state")
        .chain(["page"])
    {
        for meta in [None, Some(&modern)] {
            let mut params = json!({"name":name,"arguments":{}});
            if let Some(meta) = meta {
                params["_meta"] = meta.clone();
            }
            let reply = packed.request("tools/call", params);
            assert_eq!(refusal(&reply), (-32602, "unknown tool"), "{name} {reply}");
        }
    }
    assert_eq!(listed, expected);
    let apps = &tools[0]["inputSchema"]["properties"];
    assert_eq!(
        apps.get("launch").is_some(),
        names(&registry).contains(&"launch_app")
    );

    assert_eq!(apps["focus"]["type"], "boolean");
    let capture = &tools[1]["inputSchema"]["properties"];
    assert_eq!(capture["format"]["enum"], json!(["png", "jpeg"]));
    assert_eq!(capture["quality"]["maximum"], 95);
    assert_eq!(capture["max_width"]["minimum"], 1);
    let reply = packed.call("apps", json!({"select":7,"focus":true}));
    assert_eq!(reply["result"]["isError"], true);
    assert!(text(&reply).contains("--foreground"));
    assert!(text(&reply).contains("--allow-foreground"));
    let denied = packed.call("apps", json!({"launch":"Never launch this","focus":true}));
    assert_eq!(text(&denied), text(&reply));

    // Every packed guide is readable, correctly hashed, and free of legacy
    // browser instructions. Full registry callers retain the full guide.
    let skills = legacy.request("resources/list", json!({}));
    let resources = packed.request("resources/list", json!({}));
    let resources = resources["result"]["resources"].as_array().unwrap();
    assert_eq!(resources[0]["uri"], "cua://live/preview");
    let manifest = packed.request("skills/list", json!({}));
    let manifest = manifest["result"]["skills"][0]["resources"]
        .as_array()
        .unwrap();
    assert_eq!(resources.len(), manifest.len() + 1);
    assert_clean_surface(&json!(resources).to_string());
    for (idx, resource) in resources[1..].iter().enumerate() {
        let uri = &resource["uri"];
        let read = packed.request("resources/read", json!({"uri":uri}));
        let content = read["result"]["contents"][0]["text"].as_str().unwrap();
        assert_clean_surface(content);
        assert_eq!(content.len() as u64, resource["size"]);
        assert_eq!(manifest[idx]["uri"], *uri);
        assert_eq!(manifest[idx]["size"], resource["size"]);
        use sha2::{Digest, Sha256};
        assert_eq!(
            manifest[idx]["digest"],
            format!("sha256:{:x}", Sha256::digest(content.as_bytes()))
        );
        if uri == "skill://cua-driver/BROWSER.md" {
            assert!(
                content.contains("Page.navigate")
                    && !content.contains("sleep_ms")
                    && content.contains("V8")
            );
            assert!(!content.contains("QuickJS") && !content.contains("\"script\""));
            let full = legacy.request("resources/read", json!({"uri":uri}));
            assert!(full.to_string().contains("browser_cdp"));
        } else {
            assert_eq!(resource, &skills["result"]["resources"][idx]);
        }
    }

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
fn packed_inventory_is_identical_across_session_preferences() {
    let Some(mut client) = Client::start(&["--direct"]) else {
        return;
    };
    let expected = client.tools();
    for options in [
        &["--direct", "--allow-foreground"][..],
        &["--foreground"],
        &[
            "--direct",
            "--image-format",
            "jpeg",
            "--image-quality",
            "75",
        ],
    ] {
        let mut client = Client::start(options).unwrap();
        assert_eq!(client.tools(), expected, "{options:?}");
        if options.contains(&"--image-format") {
            let bad = client.call("browser", json!({"quality":40}));
            assert!(refusal(&bad).1.contains("image:true"), "{bad}");
        } else {
            let reply = client.call("apps", json!({"focus":true}));
            assert_eq!(text(&reply), "focus requires select or launch");
        }
    }
}

#[test]
fn browser_steps_are_validated_before_window_discovery_and_separate_from_legacy_scripts() {
    let Some(mut client) = Client::start(&["--direct", "--foreground"]) else {
        return;
    };
    let tools = client.tools();
    assert_eq!(
        tools[0]["inputSchema"]["properties"]["focus"]["type"],
        "boolean"
    );
    for args in [json!({"pid":7,"app":"Chrome"}), json!({"app":"  "})] {
        let reply = client.call("browser", args);
        assert_eq!(refusal(&reply).0, -32602);
        assert!(refusal(&reply).1.contains("app"), "{reply}");
    }
    // The second invalid step rejects the whole request without contacting
    // a browser, even when a desktop is present.
    for bad in [
        json!({"eval":" "}),
        json!({"cdp":"invalid"}),
        json!({"sleep_ms":100}),
        json!({"tab":null}),
        json!({"eval":"1","params":{}}),
    ] {
        let reply = client.call("browser", json!({"pid":7,"steps":[{"eval":"1"},bad]}));
        assert_eq!(refusal(&reply).0, -32602);
        assert!(refusal(&reply).1.contains("step 2"), "{reply}");
    }
    assert_eq!(
        refusal(&client.call("browser", json!({"script":"return 1"}))).0,
        -32602
    );
    let legacy = client.call(
        "run_script",
        json!({"script":"return [typeof browser,typeof cua.call,typeof cdp]"}),
    );
    assert_eq!(
        legacy["result"]["structuredContent"]["value"],
        json!(["undefined", "function", "undefined"]),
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
        for tool in [
            "browser",
            "browser_cdp",
            "browser_prepare",
            "get_browser_state",
            "page",
        ] {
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
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("apps") && instructions.contains("computer"));
    assert!(
        instructions.contains("grant_required")
            && instructions.contains("--grant existing-profile")
    );
    let listed =
        send_recv(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}));
    let tool_names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(tool_names, ["apps", "computer", "browser", "recording"]);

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
