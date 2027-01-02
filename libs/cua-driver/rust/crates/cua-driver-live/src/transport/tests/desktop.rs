// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop mode and named sessions through the real request loop, over a
//! scripted desktop. No call reaches this computer's screen or input.

use super::*;
use crate::{sdk_adapter::host_driver_with, Grant, Sessions};
use cua_driver_core::{
    protocol::{Content, ToolResult},
    wire::{ToolDef, Wire},
};
use cua_driver_sdk::HostPolicy;
use std::sync::Mutex as StdMutex;

/// What the scripted tools were asked to do. Tests hold the runtime lock.
static SENT: StdMutex<Vec<(String, Value)>> = StdMutex::new(Vec::new());
/// Where the scripted editor window is.
static EDITOR_X: StdMutex<f64> = StdMutex::new(0.0);

fn input(name: &'static str) -> impl Fn(Value) -> std::future::Ready<ToolResult> + Send + Sync {
    move |args| {
        // The password manager covers the right half.
        let refused = args["x"].as_f64().is_some_and(|x| x >= 100.0);
        SENT.lock().unwrap().push((name.into(), args));
        std::future::ready(if refused {
            ToolResult::error("An excluded app is under this point. Nothing was sent.")
                .with_structured(json!({"code":"excluded_app_blocked","effect":"refused"}))
        } else {
            ToolResult::text("sent").with_structured(json!({
                "effect":"unverifiable", "route":"global_input",
                "delivery":{"mode":"foreground"}
            }))
        })
    }
}

fn define(name: &str, wire: &Wire) -> ToolDef {
    wire.get_def(name).expect("a platform tool").clone()
}

fn scripted(wire: &mut Wire) {
    // The scripted desktop is unlocked, whatever this computer is.
    wire.lock_probe = Some(Arc::new(|_| Ok(())));
    wire.prompt_probe = None;
    for name in ["click", "type_text", "press_key", "drag"] {
        let def = define(name, wire);
        wire.register_handler(def, input(name));
    }
    let def = define("list_windows", wire);
    wire.register_handler(def, |_| {
        let window = |id: u64, x: f64| {
            json!({"window_id":id, "pid":4242, "app_name":"Editor", "title":"Draft",
                "bounds":{"x":x,"y":0.0,"width":90.0,"height":90.0},
                "is_on_screen":true, "z_index":id, "layer":0})
        };
        let x = *EDITOR_X.lock().unwrap();
        std::future::ready(
            ToolResult::text("1 window").with_structured(json!({"windows":[window(7, x)]})),
        )
    });
    let def = define("get_desktop_state", wire);
    wire.register_handler(def, |args| {
        std::future::ready(if args["metadata_only"] == "display" {
            ToolResult::text("displays").with_structured(json!({
                "width":200, "height":120, "scale_factor":2.0,
                "frame_origin":{"x":0,"y":0},
                "monitors":[
                    {"name":"main","display_id":"main","primary":true,"width":200,"height":120,
                     "scale":2.0,"powered":true,"frame_origin":{"x":0,"y":0},"frame_x":0,"frame_y":0},
                    {"name":"agent","display_id":"agent","primary":false,"width":160,"height":90,
                     "scale":1.0,"powered":true,"frame_origin":{"x":200,"y":0},"frame_x":200,"frame_y":0}
                ]
            }))
        } else {
            // Half the size of the display.
            let display = args["display_id"].as_str().unwrap_or("primary");
            let mut bytes = Vec::new();
            PngEncoder::new(&mut bytes)
                .write_image(&[90; 100 * 60 * 3], 100, 60, ExtendedColorType::Rgb8)
                .unwrap();
            let mut reply = ToolResult::text("picture").with_structured(json!({
                "platform":"macos", "display":display, "frame_origin":{"x":0,"y":0},
                "screenshot_width":100, "screenshot_height":60,
                "screen_width":200, "screen_height":120,
                "scale_factor":2.0, "frame_scale":2.0,
                "screenshot_mime_type":"image/png",
                "agent_overlay_capture":{"status":"not_present"}
            }));
            reply
                .content
                .push(Content::image_png(STANDARD.encode(bytes)));
            reply
        })
    });
}

fn tool(id: u64, name: &str, args: Value) -> String {
    let request = json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
        "params":{"name":name,"arguments":args}});
    format!("{request}\n")
}

/// One connection of the session `name`, like one CLI process.
async fn connection(
    sdk: &Arc<SdkAdapter>,
    sessions: &Sessions,
    name: &str,
    grant: Grant,
    calls: &[(&str, Value)],
) -> Vec<Value> {
    let parked = sessions.open(sdk, name, grant).unwrap();
    let mut parked = parked.lock().await;
    let crate::sessions::Parked {
        live,
        viewer,
        desktop,
    } = &mut *parked;
    live.driver.allow(grant);
    let (input, mut requests) = tokio::io::duplex(1 << 20);
    let (output, writer) = tokio::io::duplex(1 << 20);
    let client = async move {
        let mut output = BufReader::new(output).lines();
        let mut replies = Vec::new();
        requests.write_all(INITIALIZE.as_bytes()).await.unwrap();
        output.next_line().await.unwrap();
        for (i, (name, args)) in calls.iter().enumerate() {
            let line = tool(i as u64 + 2, name, args.clone());
            requests.write_all(line.as_bytes()).await.unwrap();
            let reply = output.next_line().await.unwrap().expect("a reply");
            replies.push(serde_json::from_str::<Value>(&reply).unwrap()["result"].take());
        }
        replies
    };
    let input = BufReader::new(input);
    let server = serve_io(live, viewer, Some(desktop), input, writer, None, true);
    let (served, replies) = tokio::join!(server, client);
    served.unwrap();
    replies
}

async fn setup(policy: &str) -> (Arc<SdkAdapter>, Sessions) {
    SENT.lock().unwrap().clear();
    *EDITOR_X.lock().unwrap() = 0.0;
    let policy = HostPolicy::parse(policy).unwrap();
    let sdk = SdkAdapter::load(host_driver_with(policy, Some(scripted)))
        .await
        .unwrap();
    (sdk, Sessions::default())
}

fn allowed() -> Grant {
    Grant {
        desktop: true,
        ..Default::default()
    }
}

fn words(reply: &Value) -> String {
    let content = reply["content"].as_array().unwrap();
    let text = content.iter().filter_map(|item| item["text"].as_str());
    text.collect::<Vec<_>>().join("\n")
}

fn sent() -> Vec<(String, Value)> {
    std::mem::take(&mut SENT.lock().unwrap())
}

fn view(reply: &Value) -> u64 {
    assert_eq!(reply["isError"], false, "{}", words(reply));
    reply["_meta"]["ai.cua/live"]["view"].as_u64().unwrap()
}

#[tokio::test]
async fn apps_lists_displays_and_selects_one() {
    let _runtime = crate::test_runtime_lock().lock().await;
    let (sdk, sessions) = setup("desktop: true").await;
    let replies = connection(
        &sdk,
        &sessions,
        "tty",
        allowed(),
        &[
            ("apps", json!({})),
            ("apps", json!({"select":"desktop","display":"agent"})),
            ("apps", json!({})),
            ("apps", json!({"select":"desktop","display":"missing"})),
            ("apps", json!({"select":4242,"display":"agent"})),
        ],
    )
    .await;
    let listed = &replies[0]["_meta"]["ai.cua/apps"];
    assert_eq!(
        listed["displays"],
        json!([
            {"id":"main","width":200,"height":120,"scale":2.0,"primary":true},
            {"id":"agent","width":160,"height":90,"scale":1.0,"primary":false}
        ]),
        "{}",
        words(&replies[0])
    );
    assert_eq!(listed["selected"], "none");
    assert!(words(&replies[0]).contains("displays: [{"));
    assert_eq!(replies[1]["isError"], false, "{}", words(&replies[1]));
    assert_eq!(
        replies[2]["_meta"]["ai.cua/apps"]["selected"],
        "desktop (display agent)"
    );
    assert_eq!(replies[3]["isError"], true);
    assert!(words(&replies[3]).contains("agent"), "names the real ones");
    assert_eq!(replies[4]["isError"], true);
    sdk.shutdown().await.unwrap();
}

/// The picture is half the display's size. The actor names picture pixels and
/// the driver alone does the math.
#[tokio::test]
async fn desktop_points_are_mapped_to_the_display_in_the_driver() {
    let _runtime = crate::test_runtime_lock().lock().await;
    let (sdk, sessions) = setup("desktop: true").await;
    let run =
        async |calls: &[(&str, Value)]| connection(&sdk, &sessions, "tty", allowed(), calls).await;
    let seen = run(&[("computer", json!({"target":"desktop"}))]).await;
    let first = view(&seen[0]);
    let images = seen[0]["content"].as_array().unwrap();
    let image = images.iter().find(|item| item["type"] == "image").unwrap();
    assert!(!image["data"].as_str().unwrap().is_empty());
    assert!(words(&seen[0]).contains("100x60"), "{}", words(&seen[0]));

    let acted = run(&[(
        "computer",
        json!({"view":first,"actions":[
            {"click":{"point":[20,30]}},
            {"type":{"point":[10,5],"value":"Ada"}},
            {"key":"enter"}
        ]}),
    )])
    .await;
    let second = view(&acted[0]);
    assert!(second > first);
    let calls = sent();
    let names: Vec<_> = calls.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["click", "click", "type_text", "press_key"]);
    assert_eq!(
        (&calls[0].1["x"], &calls[0].1["y"]),
        (&json!(40.0), &json!(60.0))
    );
    assert_eq!(
        (&calls[1].1["x"], &calls[1].1["y"]),
        (&json!(20.0), &json!(10.0))
    );
    assert!(calls
        .iter()
        .all(|(_, args)| args["delivery_mode"] == "foreground"));

    // A view is single use.
    let again = run(&[(
        "computer",
        json!({"view":first,"actions":[{"click":[1,1]}]}),
    )])
    .await;
    assert_eq!(again[0]["isError"], true);
    assert!(sent().is_empty());
    sdk.shutdown().await.unwrap();
}

#[tokio::test]
async fn desktop_input_needs_the_host_and_looking_does_not() {
    let _runtime = crate::test_runtime_lock().lock().await;
    for (policy, grant) in [
        // The connection was not started with desktop input.
        ("desktop: true", Grant::default()),
        // The host's policy wins over the connection.
        ("desktop: false", allowed()),
    ] {
        let (sdk, sessions) = setup(policy).await;
        let seen = connection(
            &sdk,
            &sessions,
            "tty",
            grant,
            &[("computer", json!({"target":"desktop"}))],
        )
        .await;
        let id = view(&seen[0]);
        let refused = connection(
            &sdk,
            &sessions,
            "tty",
            grant,
            &[("computer", json!({"view":id,"actions":[{"click":[1,1]}]}))],
        )
        .await;
        assert_eq!(refused[0]["isError"], true, "{policy}");
        let meta = &refused[0]["_meta"]["ai.cua/live"];
        assert_eq!(meta["error"]["code"], "desktop_mode_not_allowed");
        assert!(sent().is_empty(), "{policy}");
        sdk.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn an_excluded_app_stops_the_batch_with_its_own_code() {
    let _runtime = crate::test_runtime_lock().lock().await;
    let (sdk, sessions) = setup("desktop: true").await;
    let calls = [("computer", json!({"target":"desktop"}))];
    let id = view(&connection(&sdk, &sessions, "tty", allowed(), &calls).await[0]);
    let calls = [(
        "computer",
        json!({"view":id,"actions":[{"click":[10,10]},{"click":[80,10]},{"click":[10,10]}]}),
    )];
    let reply = &connection(&sdk, &sessions, "tty", allowed(), &calls).await[0];
    let meta = &reply["_meta"]["ai.cua/live"];
    assert_eq!(reply["isError"], true);
    assert_eq!(
        meta["error"],
        json!({"code":"excluded_app_blocked","step":2})
    );
    assert_eq!(
        (&meta["completed"], &meta["unattempted"]),
        (&json!(1), &json!(1))
    );
    assert_eq!(sent().len(), 2, "the third click never ran");
    sdk.shutdown().await.unwrap();
}

/// The CLI runs one process per command, so the daemon keeps its place. The
/// view still works once.
#[tokio::test]
async fn a_named_session_acts_on_its_latest_view_once() {
    let _runtime = crate::test_runtime_lock().lock().await;
    let (sdk, sessions) = setup("desktop: true").await;
    let click = [("computer", json!({"actions":[{"click":[10,10]}]}))];
    let look = [("computer", json!({"target":"desktop"}))];
    connection(&sdk, &sessions, "tty", allowed(), &look).await;
    let reply = &connection(&sdk, &sessions, "tty", allowed(), &click).await[0];
    assert_ne!(reply["isError"], true, "{}", words(reply));
    assert_eq!(sent().len(), 1);
    // Another terminal has no picture to click on.
    let reply = &connection(&sdk, &sessions, "other", allowed(), &click).await[0];
    assert_eq!(reply["isError"], true);
    // A refused plan uses the view up too.
    let stale = [("computer", json!({"view":1,"actions":[{"click":[10,10]}]}))];
    let reply = &connection(&sdk, &sessions, "tty", allowed(), &stale).await[0];
    assert!(
        words(reply).contains("stale or missing view"),
        "{}",
        words(reply)
    );
    assert!(sent().is_empty());
    sdk.shutdown().await.unwrap();
}

/// A point means what it did in the picture, or nothing is sent.
#[tokio::test]
async fn a_window_that_moved_expires_the_picture() {
    let _runtime = crate::test_runtime_lock().lock().await;
    let (sdk, sessions) = setup("desktop: true").await;
    let calls = [("computer", json!({"target":"desktop"}))];
    let id = view(&connection(&sdk, &sessions, "tty", allowed(), &calls).await[0]);
    *EDITOR_X.lock().unwrap() = 50.0;
    let calls = [("computer", json!({"view":id,"actions":[{"click":[10,10]}]}))];
    let reply = &connection(&sdk, &sessions, "tty", allowed(), &calls).await[0];
    assert_eq!(reply["isError"], true);
    assert!(words(reply).contains("windows changed"), "{}", words(reply));
    assert!(sent().is_empty());
    sdk.shutdown().await.unwrap();
}

#[tokio::test]
async fn sessions_keep_their_own_selection_until_stopped_or_idle() {
    let _runtime = crate::test_runtime_lock().lock().await;
    let (sdk, _) = setup("desktop: true").await;
    let sessions = Sessions::with_ttl(Duration::from_millis(400));
    let selected = async |name: &str| {
        let replies = connection(&sdk, &sessions, name, allowed(), &[("apps", json!({}))]).await;
        replies[0]["_meta"]["ai.cua/apps"]["selected"].clone()
    };
    let calls = [("apps", json!({"select":"desktop"}))];
    connection(&sdk, &sessions, "tty-a", allowed(), &calls).await;
    assert_eq!(selected("tty-a").await, "desktop (display primary)");
    assert_eq!(selected("tty-b").await, "none");
    let names = |list: Value| -> Vec<String> {
        let rows = list["sessions"].as_array().unwrap().clone();
        rows.iter()
            .map(|row| row["session"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names(sessions.list()), ["tty-a", "tty-b"]);
    assert!(sessions.stop("tty-b").await);
    assert!(!sessions.stop("tty-b").await);
    assert_eq!(names(sessions.list()), ["tty-a"]);
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(names(sessions.list()).is_empty());
    assert_eq!(selected("tty-a").await, "none");
    assert!(sessions.open(&sdk, " ", allowed()).is_err());
    sessions.stop_all().await;
    sdk.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_text_only_client_gets_a_note_instead_of_a_picture() {
    let _runtime = crate::test_runtime_lock().lock().await;
    let (sdk, sessions) = setup("desktop: true").await;
    let grant = Grant {
        text_only: true,
        ..allowed()
    };
    let calls = [("computer", json!({"target":"desktop"}))];
    let reply = &connection(&sdk, &sessions, "tty", grant, &calls).await[0];
    view(reply);
    let content = reply["content"].as_array().unwrap();
    assert!(content.iter().all(|item| item["type"] == "text"));
    assert!(words(reply).contains("picture left out"));
    sdk.shutdown().await.unwrap();
}

/// The primitives are for typed SDK hosts. An agent has three tools.
#[tokio::test]
async fn the_legacy_verbs_are_neither_listed_nor_reachable() {
    let _runtime = crate::test_runtime_lock().lock().await;
    let (sdk, _) = setup("desktop: true").await;
    let desktop = Desktop::from_adapter(sdk.clone());
    let listed = tools(Some(&desktop));
    let names: Vec<_> = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["apps", "computer", "browser"]);
    for verb in ["click", "list_windows", "get_desktop_state", "kill_app"] {
        let request = serde_json::from_str(&tool(1, verb, json!({}))).unwrap();
        assert!(parse_call(&request, Some(&desktop), ImageDefaults::default()).is_err());
    }
    drop(desktop);
    sdk.shutdown().await.unwrap();
}
