// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver mcp` serves `apps`, `computer` and `browser`, and `--pid` serves
//! `computer` alone. Nothing else the driver can do is listed or reachable.
//! Only ignored desktop tests list windows or send input.

use cua_driver_testkit::{DaemonDriver, RawDriver};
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
        assert_clean_surface(&reply.to_string());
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
        "| `recording` |",
        "`browser` and `recording`",
        r#""action":"get_recording_state""#,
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
            "stale packed MCP instruction {stale}"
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
fn mcp_lists_and_routes_exactly_three_tools() {
    let Some(mut packed) = Client::start(&["--direct"]) else {
        return;
    };

    let tools = packed.tools();
    let listed = names(&tools);
    assert_eq!(listed, ["apps", "computer", "browser"]);
    assert_clean_surface(&json!(tools).to_string());
    {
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
                "profile",
                "quality",
                "query",
                "steps",
                "tab",
                "window_id"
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
            json!({"pid":7,"window_id":42,"profile":"existing"}),
            json!({"app":"Google Chrome","window_id":42,"query":"Save"}),
            json!({"profile":"isolated","steps":[{"navigate":"https://example.org/"}]}),
            json!({"profile":"isolated:work_1-test","steps":[{"click":{"selector":"#save"}},{"click":{"x":10,"y":20}},{"type":{"text":"hi","selector":"#in","replace":true}},{"scroll":{"direction":"down","amount":300,"x":100,"y":100}}]}),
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
            json!({"window_id":0}),
            json!({"window_id":"42"}),
            json!({"profile":""}),
            json!({"profile":"default"}),
            json!({"profile":"isolated:"}),
            json!({"profile":"isolated:../escape"}),
            json!({"profile":"isolated:bad/name"}),
            json!({"profile": format!("isolated:{}", "a".repeat(65))}),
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
            json!({"steps":[{"navigate":""}]}),
            json!({"steps":[{"click":{"selector":""}}]}),
            json!({"steps":[{"click":{"x":-1,"y":0}}]}),
            json!({"steps":[{"click":{"selector":"#a","x":1,"y":2}}]}),
            json!({"steps":[{"type":{}}]}),
            json!({"steps":[{"scroll":{"direction":"sideways"}}]}),
            json!({"steps":[{"scroll":{"direction":"down","amount":0}}]}),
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
    let modern: Value = serde_json::from_str(MODERN).unwrap();
    let primitives = cua_driver_contract::manifest().tools;
    let primitives = primitives.iter().map(|tool| tool.name.as_str());
    for name in primitives.chain(["run_steps", "check_for_update", "page", "recording"]) {
        for meta in [None, Some(&modern)] {
            let mut params = json!({"name":name,"arguments":{}});
            if let Some(meta) = meta {
                params["_meta"] = meta.clone();
            }
            let reply = packed.request("tools/call", params);
            assert_eq!(refusal(&reply), (-32602, "unknown tool"), "{name} {reply}");
        }
    }
    let apps = &tools[0]["inputSchema"]["properties"];
    assert!(apps["launch"].is_object());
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

    // Every guide is readable, correctly hashed, and free of instructions for
    // tools an agent cannot call.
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
        }
    }

    // Nothing is selected yet, and a Stop leaves the session usable.
    let reply = packed.call("computer", json!({}));
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(
        text(&reply),
        "No app selected. Use apps to select an app, or target desktop."
    );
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
        .contains("needs a PID from apps, or \"desktop\""));
    let reply = packed.call("apps", json!({"select":7,"launch":"Notes"}));
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(text(&reply), "use either select or launch");
    assert_eq!(
        refusal(&packed.call("no_such_tool", json!({}))),
        (-32602, "unknown tool")
    );
}

#[test]
fn the_inventory_is_identical_across_session_preferences() {
    let Some(mut client) = Client::start(&["--direct"]) else {
        return;
    };
    let expected = client.tools();
    for options in [
        &["--direct", "--allow-foreground"][..],
        &["--direct", "--foreground"],
        &["--direct", "--allow-desktop"],
        &["--direct", "--live"],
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
            let allowed = options.iter().any(|option| option.contains("foreground"));
            let expected = if allowed {
                "focus requires select or launch"
            } else {
                "Window focus is disabled."
            };
            assert!(text(&reply).starts_with(expected), "{options:?}: {reply}");
        }
    }
}

#[test]
fn pid_serves_only_the_live_computer_tool() {
    let pid = std::process::id().to_string();
    let Some(mut live) = Client::start(&["--pid", &pid]) else {
        return;
    };
    assert_eq!(names(&live.tools()), ["computer"]);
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

/// A host talks to a daemon through the relay, or to the runtime directly.
/// Neither may end the session, and with it every tool, over a long text.
#[test]
fn a_long_request_is_answered_and_keeps_the_session() {
    let daemon = DaemonDriver::spawn_with_binary(env!("CARGO_BIN_EXE_cua-driver")).unwrap();
    let socket = daemon.socket();
    for args in [&["--direct"][..], &["--socket", socket]] {
        let Some(mut packed) = Client::start(args) else {
            return;
        };
        let insert = |length| json!({"view":1,"actions":[{"insert":"x".repeat(length)}]});
        let reply = packed.call("computer", insert(70_000));
        let answer = reply["result"]["content"].to_string();
        assert!(answer.contains("No app selected"), "{args:?}: {reply}");

        packed
            .driver
            .send(&json!({"jsonrpc":"2.0","id":"long","method":"tools/call",
                "params":{"name":"computer","arguments":insert(1 << 20)}}));
        let reply = packed.driver.recv();
        assert_eq!(reply["id"], Value::Null, "{args:?}: {reply}");
        assert_eq!(reply["error"]["code"], -32600, "{args:?}: {reply}");
        assert_eq!(packed.request("ping", json!({}))["result"], json!({}));
    }
}

/// What agent configurations written by host apps run, old and new.
#[test]
fn every_way_to_reach_a_daemon_serves_the_same_three_tools() {
    let daemon = DaemonDriver::spawn_with_binary(env!("CARGO_BIN_EXE_cua-driver")).unwrap();
    let socket = daemon.socket();
    for args in [
        &["--socket", socket][..],
        &["--embedded", "--socket", socket],
        &["--live", "--embedded", "--socket", socket],
        &["--foreground", "--socket", socket],
    ] {
        let mut client = Client::start(args).unwrap();
        assert_eq!(
            names(&client.tools()),
            ["apps", "computer", "browser"],
            "{args:?}"
        );
    }
}

/// A proxy whose client sent a request it cannot answer by id still ends with
/// that client.
#[test]
fn an_uncorrelatable_request_cannot_keep_the_proxy_alive() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::{Command, Stdio};
    let daemon = DaemonDriver::spawn_with_binary(env!("CARGO_BIN_EXE_cua-driver")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(["mcp", "--socket", daemon.socket()])
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":[],"method":"server/discover","params":{}})
    )
    .unwrap();
    let reply: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(reply["error"]["code"], -32600);
    assert_eq!(reply["id"], Value::Null);
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert!(lines.next().is_none());
}

#[cfg(target_os = "linux")]
#[path = "packed_mcp_surface/chrome.rs"]
mod chrome;
