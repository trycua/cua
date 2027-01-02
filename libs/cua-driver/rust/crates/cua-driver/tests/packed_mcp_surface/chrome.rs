// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! This test owns its X11 desktop, Chrome profile and local page.
//! Check the fixture's event journal and rendered controls independently of MCP.

use super::*;
use base64::Engine;
use cua_driver_testkit::{spawn_in_job, BrowserFixtureServer, ChildReaper};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn all_text(reply: &Value) -> String {
    reply["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn steps(client: &mut Client, batch: Value) -> String {
    let reply = client.call("browser", json!({"steps":batch}));
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(
        reply["result"]["_meta"]["ai.cua/live"]["completed"],
        batch.as_array().unwrap().len()
    );
    all_text(&reply)
}

fn check_jpeg(image: &Value, max_dim: u32) {
    assert_eq!(image["mimeType"], "image/jpeg");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .unwrap();
    let frame = image::load_from_memory(&bytes).unwrap();
    assert!((max_dim - 1..=max_dim).contains(&frame.width().max(frame.height())));
}

#[test]
#[ignore = "isolated Linux X11 desktop with Google Chrome, Openbox, xmessage and AT-SPI"]
fn chrome_streams_verified_tab_commands_across_native_turns() {
    let fixture = BrowserFixtureServer::start(
        r#"<!doctype html><head><title>Browser MCP test</title></head>
      <label>Name<input id="editor" placeholder="Your name"></label><button id="save">Save</button>
      <a id="report" href="/report">Report</a>
      <input type="password" value="secret-fixture-value">
      <input type="checkbox" checked><input type="radio" name="choice">
      <select id="country"><option>England</option><option>Scotland</option></select>
      <div id="host"></div><p id="result">Ready</p>
      <iframe id="frame" style="position:absolute;left:50px;top:230px;border:0"
          srcdoc="<button id='nested' style='position:absolute;left:10px;top:20px;width:100px;height:40px'>Nested</button>"></iframe>
      <button disabled aria-expanded="false">Other</button>
      <div class="find"><div><button>Find</button></div></div>
      <label>Search<input placeholder="Search jobs"></label>
      <div style="height:3000px"></div><a data-test="deep" href="/destination">Bottom link</a>
      <script>
      host.attachShadow({mode:'open'}).innerHTML='<button id="inside">Shadow button</button>';
      for(let n=0;n<20;n++)country.add(new Option('Choice '+n));
      save.onclick=e=>{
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

    let mut client = Client::start(&["--direct", "--allow-foreground"]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        let list = client.call("apps", json!({}));
        if text(&list).contains("Browser MCP test") && text(&list).contains(&pid.to_string()) {
            assert!(
                text(&list).contains(r#""cdp":"endpoint_required""#),
                "{list}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "Chrome window missing: {list}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let chrome = platform_linux::x11::list_windows(Some(pid))
        .into_iter()
        .find(|w| w.title.contains("Browser MCP test"))
        .unwrap();
    // Linux identifies Helium by executable name. The focus observer
    // doubles as a visible Helium window without a DevTools endpoint.
    let xmessage = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("xmessage"))
        .find(|path| path.is_file())
        .unwrap();
    let helium = root.path().join("helium");
    std::fs::copy(xmessage, &helium).unwrap();
    let observer = spawn_in_job(
        Command::new(helium)
            .env("HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .args(["-name", "Helium", "Focus starts here"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .unwrap();
    let helium_pid = observer.id();
    reaper.push(observer);
    let deadline = Instant::now() + Duration::from_secs(5);
    let prior = loop {
        if let Some(id) = platform_linux::x11::active_window().filter(|&id| id != chrome.xid) {
            break id;
        }
        assert!(Instant::now() < deadline, "xmessage did not take focus");
        std::thread::sleep(Duration::from_millis(20));
    };
    let missing = client.call(
        "browser",
        json!({"app":"No such browser", "steps":[{"eval":"document.title='wrong target'"}]}),
    );
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    assert!(
        all_text(&missing).contains("No visible supported browser"),
        "{missing}"
    );
    assert_eq!(missing["result"]["_meta"]["ai.cua/live"]["attempted"], 0);
    let mut other = Client::start(&["--direct", "--foreground"]).unwrap();
    let list = other.call("apps", json!({}));
    assert!(
        text(&list).contains(r#""cdp":"endpoint_required""#),
        "{list}"
    );
    // The user's own profile is never attached without being asked for.
    for args in [json!({}), json!({"pid":pid})] {
        let denied = other.call("browser", args);
        assert_eq!(denied["result"]["isError"], true, "{denied}");
        assert!(text(&denied).contains(r#"profile:"existing""#), "{denied}");
        assert!(!denied.to_string().contains("ws://"));
        assert_eq!(platform_linux::x11::active_window(), Some(prior));
    }
    let selected = client.call(
        "browser",
        json!({"pid":pid,"profile":"existing","steps":[{"eval":"document.title"}]}),
    );
    assert_eq!(selected["result"]["isError"], false, "{selected}");
    assert!(
        text(&selected).contains("1. eval: Browser MCP test"),
        "{selected}"
    );
    assert!(text(&client.call("apps", json!({}))).contains(&format!("Selected: {pid}.")));
    assert_eq!(platform_linux::x11::active_window(), Some(chrome.xid));
    assert_eq!(
        platform_linux::x11::focused_window_among(&[chrome.xid]),
        Some(chrome.xid)
    );
    // Focus permission must not upgrade native or CDP input.
    let blocked = client.call(
        "browser",
        json!({"steps":[{"cdp":"Input.insertText","params":{"text":"blocked"}}]}),
    );
    assert_eq!(
        blocked["result"]["_meta"]["ai.cua/live"]["error"]["code"], "background_unavailable",
        "{blocked}"
    );
    // Asking for the profile cannot enable remote debugging in Helium. Even
    // an explicit selector must leave Chrome in front in this case.
    let list = client.call("apps", json!({}));
    assert!(
        text(&list).contains(r#""cdp":"endpoint_required""#),
        "{list}"
    );
    let manual = client.call(
        "browser",
        json!({"pid":helium_pid,"profile":"existing","steps":[{"eval":"document.title"}]}),
    );
    assert_eq!(manual["result"]["isError"], true, "{manual}");
    assert_eq!(manual["result"]["_meta"]["ai.cua/live"]["attempted"], 0);
    assert!(
        all_text(&manual).contains("helium://inspect/#remote-debugging"),
        "{manual}"
    );
    assert_eq!(platform_linux::x11::active_window(), Some(chrome.xid));
    drop(client);

    let mut client = Client::start(&[
        "--direct",
        "--foreground",
        "--image-format",
        "jpeg",
        "--image-quality",
        "75",
    ])
    .unwrap();
    let first = client.call(
        "browser",
        json!({"app":chrome.app_name, "profile":"existing"}),
    );
    assert_eq!(first["result"]["isError"], false, "{first}");
    for expected in [
        "Tabs: *t1",
        "#editor",
        "#save",
        "#host >>> #inside",
        "Shadow button",
        ".find button",
        r#"input[placeholder="Search jobs"]"#,
        "#frame >> #nested \"Nested\" @(110,270)",
        "placeholder=\"Your name\"",
        "[disabled,collapsed]",
        "href=\"/report\"",
        "[checked]",
        "[unchecked]",
        "Scotland",
        "@(",
    ] {
        assert!(
            text(&first).contains(expected),
            "missing {expected} in {first}"
        );
    }
    assert!(!text(&first).contains("secret-fixture-value"));
    assert!(!text(&first).contains("Bottom link"));
    let filtered = client.call("browser", json!({"query":"missing|destination|Choice 19"}));
    assert!(
        text(&filtered).contains("Bottom link") && text(&filtered).contains("offscreen"),
        "{filtered}"
    );
    assert!(text(&filtered).contains("Choice 19") && !text(&filtered).contains("#editor"));
    let same = client.call("browser", json!({"pid":pid}));
    assert!(text(&same).contains("no page changes"), "{same}");
    let evaluated = steps(
        &mut client,
        json!([
            {"tab":"t1"}, {"eval":"return await Promise.resolve(document.title)"},
            {"eval":"[typeof process, typeof cua, typeof window]"},
            {"eval":"window.tests=(window.tests||0)+1; await Promise.resolve(); [window.tests,42]"},
            {"eval":"Promise.resolve('resolved')"},
            {"eval":"await Promise.resolve(); return 7"}
        ]),
    );
    assert!(
        evaluated.contains("2. eval: Browser MCP test")
            && evaluated.contains(r#"["undefined","undefined","object"]"#)
            && evaluated.contains("4. eval: [1,42]")
            && evaluated.contains("5. eval: resolved")
            && evaluated.contains("6. eval: 7"),
        "{evaluated}"
    );
    let apps = client.call("apps", json!({}));
    assert!(text(&apps).contains(r#""cdp":"attached""#) && text(&apps).contains(r#""windows":["#));
    assert!(text(&apps).contains(&format!("Selected: {pid}.")));
    let view = client.call("computer", json!({"max_width":600,"image_only":true}));
    assert_eq!(view["result"]["isError"], false, "{}", text(&view));
    let image = view["result"]["content"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    check_jpeg(image, 600);
    let replay = client.call(
        "computer",
        json!({"replay":true,"image_only":true,"max_width":600}),
    );
    assert_eq!(replay["result"]["isError"], false, "{}", all_text(&replay));
    for block in replay["result"]["content"].as_array().unwrap() {
        if block["type"] == "image" {
            check_jpeg(block, 600);
        }
    }

    let middle = steps(
        &mut client,
        json!([{"eval":"editor.focus(); (()=>{const r=save.getBoundingClientRect();return [r.x+r.width/2,r.y+r.height/2]})()"}]),
    );
    assert!(middle.contains("Focused: #editor"), "{middle}");
    let position: Vec<f64> = serde_json::from_str(
        middle
            .lines()
            .next()
            .unwrap()
            .strip_prefix("1. eval: ")
            .unwrap(),
    )
    .unwrap();
    let saved = steps(
        &mut client,
        json!([
            {"cdp":"Input.insertText","params":{"text":"Ada"}},
            {"cdp":"Input.dispatchMouseEvent","params":{"type":"mousePressed","x":position[0],"y":position[1],"button":"left","clickCount":1}},
            {"cdp":"Input.dispatchMouseEvent","params":{"type":"mouseReleased","x":position[0],"y":position[1],"button":"left","clickCount":1}}
        ]),
    );
    assert!(saved.contains("Saved Ada"), "{saved}");
    let delta = steps(
        &mut client,
        json!([{"eval":"result.textContent='Updated'"}]),
    );
    assert!(
        delta.contains("[delta") && delta.contains("+ Updated"),
        "{delta}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fixture.has_observed("Ada") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fixture.snapshot(), json!({"name":"Ada","trusted":true}));
    let stale = client.call(
        "computer",
        json!({
            "view":replay["result"]["_meta"]["ai.cua/live"]["view"],
            "actions":[{"click":{"point":[0,0]}}]
        }),
    );
    assert_eq!(stale["result"]["isError"], true);
    assert_eq!(stale["result"]["_meta"]["ai.cua/live"]["attempted"], 0);
    let pic = client.call("browser", json!({"tab":"t1","image":true,"max_width":500}));
    assert_eq!(pic["result"]["isError"], false, "{}", text(&pic));
    check_jpeg(&pic["result"]["content"][1], 500);
    let png = client.call(
        "browser",
        json!({"image":true,"format":"png","max_width":500}),
    );
    assert_eq!(png["result"]["content"][1]["mimeType"], "image/png");
    assert_eq!(
        client.call("apps", json!({"select":pid,"focus":true}))["result"]["isError"],
        false
    );

    for (command, reason) in [
        (json!({"cdp":"Network.getCookies"}), "policy blocked"),
        (json!({"cdp":"Page.captureScreenshot"}), "image:true"),
        (
            json!({"cdp":"Browser.setDownloadBehavior"}),
            "policy blocked",
        ),
        (json!({"cdp":"DOM.setFileInputFiles"}), "policy blocked"),
        (
            json!({"cdp":"Page.navigate","params":{"url":"file:///tmp"}}),
            "absolute http",
        ),
        (json!({"eval":"throw Error(42)"}), "Error: 42"),
    ] {
        let reply = client.call("browser",json!({"steps":[
            {"eval":"result.textContent='Retained'"},command,{"eval":"result.textContent='Skipped'"}
        ]}));
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let message = all_text(&reply);
        assert!(
            message.contains("1. eval: Retained")
                && message.contains(reason)
                && message.contains("Step 2")
                && message.contains("Tabs: *t1")
                && !message.contains("Skipped"),
            "{reply}"
        );
        let meta = &reply["result"]["_meta"]["ai.cua/live"];
        assert_eq!(meta["attempted"], 2);
        assert_eq!(meta["completed"], 1);
        assert_eq!(meta["unattempted"], 1);
        assert_eq!(meta["error"]["step"], 2);
    }
    for (index, message) in [
        "Illegal return statement",
        "await is only valid in async functions and the top level bodies of modules",
    ]
    .iter()
    .enumerate()
    {
        let code = format!("window.times=(window.times||0)+1; throw new SyntaxError('{message}')");
        let throwing = client.call("browser", json!({"steps":[{"eval":code}]}));
        assert_eq!(throwing["result"]["isError"], true, "{throwing}");
        let count = steps(&mut client, json!([{"eval":"window.times"}]));
        assert_eq!(
            count.lines().next().unwrap(),
            format!("1. eval: {}", index + 1)
        );
    }
    let start = Instant::now();
    let modal = client.call("browser", json!({"steps":[{"eval":"alert('Modal')"}]}));
    assert!(
        all_text(&modal).contains("Page.handleJavaScriptDialog"),
        "{modal}"
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    steps(
        &mut client,
        json!([{"cdp":"Page.handleJavaScriptDialog","params":{"accept":true}}]),
    );
    let opened = steps(
        &mut client,
        json!([{"eval":"window.second=window.open('about:blank','_blank'); await new Promise(r => setTimeout(r, 300)); !!second"}]),
    );
    assert!(opened.contains("t2"), "{opened}");
    let switch = steps(
        &mut client,
        json!([{"tab":"t2"},{"eval":"location.href"},{"tab":"t1"},{"eval":"document.title"}]),
    );
    assert!(
        switch.contains("2. eval: about:blank") && switch.contains("4. eval: Browser MCP test"),
        "{switch}"
    );
    // Let the selected popup close itself on its next message. A timer in
    // the background opener can be throttled, racing selection and refresh.
    let mut closed = steps(
        &mut client,
        json!([
            {"tab":"t2"},
            {"eval":"window.addEventListener('message', () => window.close(), {once:true}); window.postMessage('close', '*')"}
        ]),
    );
    if !closed.contains("Selected tab closed. Switched to t1.") {
        std::thread::sleep(Duration::from_millis(300));
        let follow_up = client.call("browser", json!({}));
        assert_eq!(follow_up["result"]["isError"], false, "{follow_up}");
        closed = all_text(&follow_up);
    }
    assert!(
        closed.contains("Selected tab closed. Switched to t1.") && closed.contains("Tabs: *t1"),
        "{closed}"
    );
    let nav = steps(
        &mut client,
        json!([{"cdp":"Page.navigate","params":{"url":fixture.page_url()}}]),
    );
    assert!(
        nav.contains("#editor") && !nav.contains("no page changes"),
        "{nav}"
    );
    // A pending V8 promise is interrupted by the document it navigates to.
    // Finish the batch in the new document without replaying that navigation.
    let nav = steps(
        &mut client,
        json!([
            {"eval":"new Promise(() => location.assign('/fixture?from=eval'))"},
            {"eval":"[document.readyState, location.search]"}
        ]),
    );
    assert!(
        nav.contains("1. eval: navigated") && nav.contains("?from=eval") && nav.contains("#editor"),
        "{nav}"
    );
    assert!(!nav.contains("loading"), "{nav}");
    assert_eq!(client.request("stop", json!({}))["result"]["stopped"], true);
    let apps = client.call("apps", json!({}));
    assert!(!text(&apps).contains(r#""cdp":"attached""#));
}
