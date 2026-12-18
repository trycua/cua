// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver mcp` packs the canonical registry into `apps`, `computer` and
//! the capability-gated `browser` and `recording` routers. `--legacy-mcp`
//! lists the registry itself, and `--pid` serves `computer` alone. Nothing
//! here lists windows or sends input.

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
    // Each router lists exactly the registry tools of its capability families.
    let mut routers = vec![];
    for (router, families) in [
        ("browser", &["browser.", "page."][..]),
        ("recording", &["recording."][..]),
    ] {
        let members: Vec<&str> = registry
            .iter()
            .filter(|tool| {
                tool["capabilities"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .any(|cap| families.iter().any(|family| cap.starts_with(family)))
            })
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        let Some(tool) = tools.iter().find(|tool| tool["name"] == router) else {
            assert!(members.is_empty(), "{router} is missing");
            continue;
        };
        routers.push(router);
        assert_eq!(
            tool["inputSchema"]["properties"]["action"]["enum"],
            json!(members)
        );
        assert_eq!(tool["inputSchema"]["required"], json!(["action"]));
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }
    assert_eq!(listed[2..], routers[..]);
    let apps = &tools[0]["inputSchema"]["properties"];
    assert_eq!(
        apps.get("launch").is_some(),
        names(&registry).contains(&"launch_app")
    );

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

    if routers.contains(&"browser") {
        assert_eq!(
            refusal(&packed.call("browser", json!({"action":"list_windows"}))),
            (-32602, "unknown browser action")
        );
        let reply = packed.call("browser", json!({"action":"page","target":1}));
        assert_eq!(refusal(&reply).0, -32602);
        assert!(refusal(&reply)
            .1
            .starts_with("Invalid browser request, nothing sent: unknown field `target`"));
    }

    // A routed or unlisted registry call answers exactly as the registry
    // does, in either protocol era.
    if routers.contains(&"recording") {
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
        ("run_actions", json!({})),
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
fn pid_serves_only_the_live_computer_tool() {
    let pid = std::process::id().to_string();
    for args in [&["--pid", &pid][..], &["--live", "--pid", &pid][..]] {
        let Some(mut live) = Client::start(args) else {
            return;
        };
        assert_eq!(names(&live.tools()), ["computer"], "{args:?}");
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
