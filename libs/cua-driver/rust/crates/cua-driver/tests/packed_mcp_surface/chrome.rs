// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! This test owns its X11 desktop, Chrome profile, local page and downloads.
//! Check the fixture's event journal and file contents independently of MCP.

use super::*;
use base64::Engine;
use cua_driver_testkit::{spawn_in_job, BrowserFixtureServer, ChildReaper};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn script(client: &mut Client, script: &str) -> Value {
    let reply = client.call("browser", json!({"script":script}));
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert!(reply["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["type"] == "text"));
    reply
}

fn pending(client: &mut Client) -> Value {
    let reply = script(client, "browser.page().download({name:'Report'})");
    let line = text(&reply);
    serde_json::from_str(&line[line.find('{').unwrap()..]).unwrap()
}

#[test]
#[ignore = "isolated Linux X11 desktop with Google Chrome, Openbox and AT-SPI"]
fn chrome_preserves_page_and_checks_download_approval_across_native_turns() {
    let fixture = BrowserFixtureServer::start(
        r#"<!doctype html><head><title>Browser MCP test</title></head>
      <label>Name<input id="editor"></label><button id="save">Save</button>
      <a href="/download" download>Report</a><p id="result"></p>
      <script>save.onclick=e=>{
        result.textContent="Saved "+editor.value;
        fetch('/state',{method:"POST",body:JSON.stringify({name:editor.value,trusted:e.isTrusted})});
      }</script>"#,
    );
    let root = tempfile::tempdir().unwrap();
    let mut reaper = ChildReaper::new();
    let child = spawn_in_job(
        Command::new("google-chrome")
            .env("HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .arg(format!(
                "--user-data-dir={}",
                root.path().join("profile").display()
            ))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--password-store=basic",
                "--ozone-platform=x11",
                "--force-renderer-accessibility",
                "--disable-background-networking",
                "--disable-component-update",
                "--remote-debugging-port=0",
                "--window-size=1200,850",
                fixture.page_url(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .unwrap();
    let pid = child.id();
    reaper.push(child);

    let mut client =
        Client::start(&["--direct", "--foreground", "--grant", "existing-profile"]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(35);
    let window = loop {
        let list = client.call("browser", json!({}));
        assert_eq!(list["result"]["isError"], false, "{list}");
        let windows: Vec<Value> = serde_json::from_str(text(&list)).unwrap();
        if let Some(window) = windows.iter().find(|w| {
            w["pid"] == pid
                && w["activeTabHint"]
                    .as_str()
                    .is_some_and(|s| s.contains("Browser MCP test"))
        }) {
            assert_eq!(window["cdp"], "attach");
            assert_eq!(window["engine"], "chromium");
            assert!(window.get("endpoint").is_none() && window.get("target_id").is_none());
            break window["window_id"].as_u64().unwrap();
        }
        assert!(Instant::now() < deadline, "Chrome window missing: {list}");
        std::thread::sleep(Duration::from_millis(100));
    };
    let attach =
        format!("browser.attach({{pid:{pid},window_id:{window}}},{{strategy:'existing_profile'}})");
    let mut other = Client::start(&["--direct", "--foreground"]).unwrap();
    let denied = other.call("browser", json!({"script":attach}));
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert!(!denied.to_string().contains("ws://"));
    let attached = script(&mut client, &attach);
    assert!(attached["result"]["content"]
        .to_string()
        .contains("textbox"));
    let windows = script(&mut client, "return await browser.list()");
    assert!(text(&windows).contains(r#""cdp":"attached""#));
    let apps = client.call("apps", json!({}));
    assert!(text(&apps).contains(r#""cdp":"attached""#) && text(&apps).contains(r#""windows":["#));
    assert_eq!(
        client.call("apps", json!({"select":pid,"focus":true}))["result"]["isError"],
        false
    );
    let view = client.call(
        "computer",
        json!({"format":"jpeg","quality":65,"max_width":600,"image_only":true}),
    );
    assert_eq!(view["result"]["isError"], false, "{}", text(&view));
    let image = view["result"]["content"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(image["mimeType"], "image/jpeg");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .unwrap();
    let frame = image::load_from_memory(&bytes).unwrap();
    // The aspect-preserving resizer can round the long edge down one pixel.
    assert!((599..=600).contains(&frame.width().max(frame.height())));

    let saved = script(
        &mut client,
        r#"
        const p = browser.page();
        const tabs = p.tabs();
        p.tab(tabs[0].id);
        const field = p.waitFor({role:"textbox",name:"Name"})[0];
        p.type("Ada",field,{replace:true});
        await p.click({role:"button",name:"Save"});
    "#,
    );
    assert!(text(&saved).contains("Saved Ada"), "{saved}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fixture.has_observed("Ada") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fixture.snapshot(), json!({"name":"Ada","trusted":true}));
    let stale = client.call(
        "computer",
        json!({
            "view":view["result"]["_meta"]["ai.cua/live"]["view"],
            "actions":[{"click":{"point":[0,0]}}]
        }),
    );
    assert_eq!(stale["result"]["isError"], true);
    assert_eq!(stale["result"]["_meta"]["ai.cua/live"]["attempted"], 0);
    let pic = client.call(
        "browser",
        json!({"script":"browser.page().snapshot({image:true,format:'jpeg',quality:70,max_width:500})"}),
    );
    assert_eq!(
        pic["result"]["content"][1]["mimeType"],
        "image/jpeg",
        "{}",
        text(&pic)
    );
    let late = client.call(
        "browser",
        json!({"script":"const p=browser.page();p.download({name:'Report'});p.tabs()"}),
    );
    assert_eq!(late["result"]["isError"], true);
    assert!(late.to_string().contains("last call"));

    let downloads = tempfile::tempdir().unwrap();
    let mut request = pending(&mut client);
    request["destinationRoot"] = json!(downloads.path().canonicalize().unwrap());
    assert_eq!(
        refusal(&other.call("browser_download", request.clone())).0,
        -32602
    );
    let mut changed = request.clone();
    changed["ref"] = json!("p0:1");
    assert_eq!(refusal(&client.call("browser_download", changed)).0, -32602);
    assert_eq!(
        refusal(&client.call("browser_download", request.clone())).0,
        -32602
    );
    let mut expired = pending(&mut client);
    expired["destinationRoot"] = request["destinationRoot"].clone();
    script(&mut client, "return 42");
    assert_eq!(refusal(&client.call("browser_download", expired)).0, -32602);
    let mut approved = pending(&mut client);
    approved["destinationRoot"] = request["destinationRoot"].clone();
    assert_eq!(downloads.path().read_dir().unwrap().count(), 0);
    let receipt = client.call("browser_download", approved.clone());
    assert_ne!(receipt["result"]["isError"], true, "{receipt}");
    assert_eq!(
        refusal(&client.call("browser_download", approved)).0,
        -32602
    );
    let mut files = downloads.path().read_dir().unwrap();
    let file = files.next().unwrap().unwrap();
    assert_eq!(
        std::fs::read(file.path()).unwrap(),
        b"CUA_DRIVER_BROWSER_DOWNLOAD_FIXTURE_V1\n"
    );
    assert!(files.next().is_none());
    assert_eq!(client.request("stop", json!({}))["result"]["stopped"], true);
    let detached = client.call("browser", json!({"script":"browser.page()"}));
    assert_eq!(detached["result"]["isError"], true);
}
