// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver mcp` packs the canonical registry into `apps`, `computer` and
//! the capability-gated `browser` and `recording` routers. `--legacy-mcp`
//! lists the registry itself, and `--pid` serves `computer` alone. Only the
//! opt-in GTK test lists windows and sends input.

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

#[test]
fn codemode_separates_download_approval_and_preflights_before_any_effect() {
    let Some(mut client) = Client::start(&["--direct", "--codemode"]) else {
        return;
    };
    let inventory = client.tools();
    assert_eq!(names(&inventory), ["computer", "browser_download"]);
    assert_eq!(inventory[1]["annotations"]["destructiveHint"], true);
    assert_eq!(
        refusal(&client.call("browser_download", json!({"request":"forged"}))).0,
        -32602
    );
    assert!(inventory[0]["description"]
        .as_str()
        .unwrap()
        .contains("interface Win"));
    let contract = inventory[0]["description"].as_str().unwrap();
    for member in [
        "cua.apps()",
        "window_id",
        "cdp:",
        "attach(",
        "max_width",
        "quality",
    ] {
        assert!(contract.contains(member), "missing {member}");
    }
    for name in [
        "apps",
        "browser",
        "run_script",
        "list_windows",
        "bring_to_front",
    ] {
        assert_eq!(refusal(&client.call(name, json!({}))).0, -32602, "{name}");
    }
    for request in [
        json!({"foreground":true}),
        json!({"script":"return 1","session":"x"}),
        json!({"actions":[]}),
    ] {
        assert_eq!(refusal(&client.call("computer", request)).0, -32602);
    }
    for (script, reason) in [
        ("cua.sleep(0); const w=cua.window(); w.cilck(1)", "cilck"),
        (
            "cua.sleep(0); cua.window().snapshot({quailty:85})",
            "quailty",
        ),
        (
            "cua.sleep(0); cua.window().click(2,{modifer:[]})",
            "modifer",
        ),
        ("cua.sleep(0); cua.window({pid:1, unknown:2})", "unknown"),
        (
            "cua.sleep(0); cua.window().attach({approved:true})",
            "approved",
        ),
        ("cua.sleep(0); const a = ;", "script"),
    ] {
        let reply = client.call("computer", json!({"script":script}));
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert_eq!(
            reply["result"]["_meta"]["ai.cua/live"]["attempted"], 0,
            "{reply}"
        );
        assert!(text(&reply).contains(reason), "{reply}");
    }
}

#[test]
fn codemode_supports_typed_synchronous_and_awaited_calls_and_caught_failures() {
    let Some(mut client) = Client::start(&["--direct", "--codemode"]) else {
        return;
    };
    let reply = client.call(
        "computer",
        json!({"script":r#"
        type Count = number;
        const values: Count[] = [1,2,3];
        const f = (n: number): number => n * 2;
        cua.sleep(1);
        await cua.sleep(1);
        try { cua.sleep(-1); return 'no error'; } catch(e) {
            return [f(values[1]!), e.name, typeof globalThis.__host, typeof globalThis.__api];
        }
    "#}),
    );
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(text(&reply), r#"[4,"CuaError","undefined","undefined"]"#);
    let receipt = &reply["result"]["_meta"]["ai.cua/live"];
    assert_eq!(receipt["attempted"], 3, "{reply}");
    assert_eq!(receipt["completed"], 2, "{reply}");
    assert_eq!(receipt["timeline"]["steps"][2]["ok"], false);
    let stale = client.call("computer", json!({"script":"cua.sleep(0)","view":1}));
    assert_eq!(stale["result"]["isError"], true);
    assert_eq!(stale["result"]["_meta"]["ai.cua/live"]["attempted"], 0);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "isolated Xvfb, Openbox and GTK3 with AT-SPI"]
fn codemode_observes_a_delayed_prompt_and_its_surviving_parent() {
    use cua_driver_testkit::{harness_app, ChildReaper};
    use std::process::Command;
    use std::time::{Duration, Instant};

    let mut client = Client::start(&["--direct", "--codemode"]).expect("start driver");
    let exe = std::env::var_os("HARNESS_GTK3_EXE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| harness_app("harness-gtk3", "CuaTestHarness.Gtk3"));
    let mut reaper = ChildReaper::new();
    let mut launch = |prompt: bool| {
        let child = Command::new(&exe)
            .env("CUA_GTK3_DELAYED_PROMPT", if prompt { "1" } else { "0" })
            .spawn()
            .unwrap();
        let pid = child.id();
        reaper.push(child);
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let list = client.call("computer", json!({}));
            let apps: Vec<Value> = serde_json::from_str(text(&list)).unwrap();
            if let Some(window) = apps
                .iter()
                .find(|a| a["pid"] == pid)
                .and_then(|app| app["window_id"].as_u64())
            {
                break (pid, window);
            }
            assert!(Instant::now() < deadline, "no window for {pid}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let (pid, parent) = launch(true);
    launch(false); // Leave another process in front.
    let open = client.call(
        "computer",
        json!({"script":format!(r#"
        const w = cua.window({pid})
        w.set({{name:"txt-input"}}, "new value")
        const prompt = w.snapshot()
        try {{ w.click(0) }} catch (e) {{
            if (e.message.includes("window changed")) return prompt
            throw e
        }}
        throw Error("old handle accepted a click")
    "#)}),
    );
    assert_eq!(open["result"]["isError"], false, "{open}");
    let meta = &open["result"]["_meta"]["ai.cua/live"];
    assert_ne!(meta["window"].as_u64().unwrap(), parent);
    assert!(open["result"]["content"]
        .to_string()
        .contains("Keep private"));
    let close = client.call("computer", json!({
        "view":meta["view"],
        "script":r#"const w = cua.window(); w.click({name:"Keep private"}); return w.snapshot()"#
    }));
    assert_eq!(close["result"]["isError"], false, "{close}");
    let next = &close["result"]["_meta"]["ai.cua/live"];
    assert_eq!(next["window"], parent);
    assert_ne!(next["view"], meta["view"]);
    assert!(close["result"]["content"]
        .to_string()
        .contains("private=True value=new value"));
}
