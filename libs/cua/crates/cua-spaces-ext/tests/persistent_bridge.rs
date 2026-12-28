// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The host side of a persistent agent's bridge, against the in-process
//! spacesd mock: the pipe's files are read by offset, each request is
//! answered as the agent, and the agent's tools keep to the agent's rights
//! (drive rules, computer grants). Nothing runs in a guest; no host effects.

use std::time::{Duration, Instant};

use cua_spaces::Spaces;
use cua_spaces_ext::SpacesPersistent as _;
use cua_spaces_ext::persistent::{AgentSpec, bridge};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use serde_json::{Value, json};

const TOKEN: &str = "persistent-bridge-token-0123456789";
const RUN_DIR: &str = "/home/cua/.cua/agents/run-00000001";

async fn setup() -> (MockServer, tempfile::TempDir, Spaces, String) {
    let srv = MockServer::start(MockAuth {
        token: Some(TOKEN.into()),
        ..Default::default()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let spaces = cua_spaces_ext::register(
        Spaces::builder().home(home.path()),
        cua_volume::Drive::open_local(home.path()),
        None,
    )
    .build();
    let info = spaces
        .add(
            &format!("http://{}", srv.addr),
            Some(TOKEN.into()),
            Some("bridge-space".into()),
        )
        .await
        .unwrap();
    (srv, home, spaces, info.id)
}

fn rpc(id: u64, method: &str, params: Value) -> String {
    format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    )
}

fn call(id: u64, tool: &str, args: Value) -> String {
    rpc(id, "tools/call", json!({"name": tool, "arguments": args}))
}

/// Waits until `path` holds `n` complete lines (bounded) and parses them.
async fn answers(srv: &MockServer, path: &str, n: usize) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text = srv
            .state
            .file(path)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let lines: Vec<Value> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        if lines.len() >= n || Instant::now() > deadline {
            assert_eq!(lines.len(), n, "answers in {path}: {text}");
            return lines;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn by_id(lines: &[Value], id: u64) -> Value {
    lines
        .iter()
        .find(|l| l["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("no answer {id} in {lines:?}"))
}

#[tokio::test]
async fn a_restarted_bridge_does_not_repeat_answered_calls() {
    let (srv, _home, spaces, space_id) = setup().await;
    let p = spaces.persistent();
    let rec = p
        .create(AgentSpec {
            name: "ada".into(),
            harness: "claude-code".into(),
            space: space_id.clone(),
            ..Default::default()
        })
        .unwrap();
    let space = spaces.space(&space_id).await.unwrap();
    let guest = space.spacesd().unwrap().clone();
    let server = bridge::server(&spaces, p.clone(), &rec, "run-00000001");
    let pipe_in = format!("{RUN_DIR}/bridge/restart.in");
    let pipe_out = format!("{RUN_DIR}/bridge/restart.out");
    let mut requests = call(1, "notify_user", json!({"title": "First", "body": "Once"}));
    requests.push_str(&call(
        2,
        "thread_post",
        json!({"text": "The lesson summary."}),
    ));
    srv.state.put_file(&pipe_in, requests.clone().into_bytes());
    srv.state.put_file(&pipe_out, vec![]);
    let mut state = bridge::BridgeState::default();
    assert_eq!(
        bridge::pump(&guest, RUN_DIR, &mut state, &server)
            .await
            .unwrap(),
        2
    );
    let initial = answers(&srv, &pipe_out, 2).await;
    assert_eq!(
        by_id(&initial, 2)["result"]["isError"],
        false,
        "{initial:?}"
    );
    assert_eq!(p.feed().list(false, None).unwrap().len(), 1);

    // The daemon lost all memory while the same guest pipe stayed open.
    // This unanswered request must still run, and string and numeric IDs
    // must not be confused when matching the old responses.
    requests.push_str(&format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0", "id": "1", "method": "tools/call",
            "params": {"name": "notify_user", "arguments": {"title": "Second", "body": "New"}}
        })
    ));
    srv.state.put_file(&pipe_in, requests.clone().into_bytes());
    let mut restarted = bridge::BridgeState::default();
    let fresh_server = bridge::server(&spaces, p.clone(), &rec, "run-00000001");
    assert_eq!(
        bridge::pump(&guest, RUN_DIR, &mut restarted, &fresh_server)
            .await
            .unwrap(),
        1,
        "a restart replayed completed MCP calls"
    );
    answers(&srv, &pipe_out, 3).await;
    let mut titles: Vec<_> = p
        .feed()
        .list(false, None)
        .unwrap()
        .into_iter()
        .map(|n| n.title)
        .collect();
    titles.sort();
    assert_eq!(titles, ["First", "Second"]);
    let result = fresh_server
        .call("thread_read", json!({"space": space_id, "limit": 100}))
        .await;
    let result = cua_spaces::extension::outcome_json(result).unwrap();
    let summaries = result["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["text"] == "The lesson summary.")
        .count();
    assert_eq!(summaries, 1);
    assert_eq!(
        bridge::pump(&guest, RUN_DIR, &mut restarted, &fresh_server)
            .await
            .unwrap(),
        0
    );

    // A later reuse of a completed numeric ID still represents a new call.
    requests.push_str(&call(
        1,
        "notify_user",
        json!({"title": "Third", "body": "New"}),
    ));
    srv.state.put_file(&pipe_in, requests.into_bytes());
    let mut restarted_again = bridge::BridgeState::default();
    assert_eq!(
        bridge::pump(&guest, RUN_DIR, &mut restarted_again, &fresh_server)
            .await
            .unwrap(),
        1
    );
    answers(&srv, &pipe_out, 4).await;
    let mut titles: Vec<_> = p
        .feed()
        .list(false, None)
        .unwrap()
        .into_iter()
        .map(|n| n.title)
        .collect();
    titles.sort();
    assert_eq!(titles, ["First", "Second", "Third"]);
}

#[tokio::test]
async fn bridge_recovery_refuses_ambiguous_receipts_without_consuming_requests() {
    let (srv, _home, spaces, space_id) = setup().await;
    let p = spaces.persistent();
    let rec = p
        .create(AgentSpec {
            name: "ada".into(),
            harness: "claude-code".into(),
            space: space_id.clone(),
            ..Default::default()
        })
        .unwrap();
    let space = spaces.space(&space_id).await.unwrap();
    let guest = space.spacesd().unwrap().clone();
    let server = bridge::server(&spaces, p.clone(), &rec, "run-00000001");
    let pipe_in = format!("{RUN_DIR}/bridge/recovery.in");
    let pipe_out = format!("{RUN_DIR}/bridge/recovery.out");
    srv.state.put_file(
        &pipe_in,
        call(1, "notify_user", json!({"title": "Old", "body": "Once"})).into_bytes(),
    );
    let mut state = bridge::BridgeState::default();
    for (receipt, reason) in [
        ("{", "incomplete"),
        ("broken\n", "invalid"),
        (
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
            "invalid",
        ),
        ("{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":null}\n", "invalid"),
        (
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":\"bad\",\"message\":\"failed\"}}\n",
            "invalid",
        ),
        (
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32603}}\n",
            "invalid",
        ),
        (
            "[[{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}]]\n",
            "invalid",
        ),
    ] {
        srv.state.put_file(&pipe_out, receipt.as_bytes().to_vec());
        let error = bridge::pump(&guest, RUN_DIR, &mut state, &server)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("agent: bridge response journal contains an {reason} response")
        );
        assert!(p.feed().list(false, None).unwrap().is_empty());
    }
    // A repaired journal is reread; a response spanning download chunks
    // still suppresses its completed request, without publishing anything.
    let receipt = format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "id": 1, "result": "x".repeat(70_000)})
    );
    srv.state.put_file(&pipe_out, receipt.into_bytes());
    assert_eq!(
        bridge::pump(&guest, RUN_DIR, &mut state, &server)
            .await
            .unwrap(),
        0
    );
    assert!(p.feed().list(false, None).unwrap().is_empty());
}

#[tokio::test]
async fn bridge_recovery_keeps_unanswered_members_of_a_batch() {
    let (srv, _home, spaces, space_id) = setup().await;
    let p = spaces.persistent();
    let rec = p
        .create(AgentSpec {
            name: "ada".into(),
            harness: "claude-code".into(),
            space: space_id.clone(),
            ..Default::default()
        })
        .unwrap();
    let space = spaces.space(&space_id).await.unwrap();
    let guest = space.spacesd().unwrap().clone();
    let server = bridge::server(&spaces, p.clone(), &rec, "run-00000001");
    let pipe_in = format!("{RUN_DIR}/bridge/batch.in");
    let pipe_out = format!("{RUN_DIR}/bridge/batch.out");
    let old: Value = serde_json::from_str(&call(
        1,
        "notify_user",
        json!({"title": "Old", "body": "Once"}),
    ))
    .unwrap();
    let new: Value = serde_json::from_str(&call(
        2,
        "notify_user",
        json!({"title": "New", "body": "Once"}),
    ))
    .unwrap();
    srv.state
        .put_file(&pipe_in, format!("{}\n", json!([old, new])).into_bytes());
    srv.state.put_file(
        &pipe_out,
        format!("{}\n", json!([{"jsonrpc": "2.0", "id": 1, "result": {}}])).into_bytes(),
    );
    let mut state = bridge::BridgeState::default();
    assert_eq!(
        bridge::pump(&guest, RUN_DIR, &mut state, &server)
            .await
            .unwrap(),
        1
    );
    let replies = answers(&srv, &pipe_out, 2).await;
    assert_eq!(replies[1].as_array().unwrap().len(), 1);
    assert_eq!(replies[1][0]["id"], 2);
    let mut titles: Vec<_> = p
        .feed()
        .list(false, None)
        .unwrap()
        .into_iter()
        .map(|n| n.title)
        .collect();
    titles.sort();
    assert_eq!(titles, ["New"]);
    let mut restarted = bridge::BridgeState::default();
    assert_eq!(
        bridge::pump(&guest, RUN_DIR, &mut restarted, &server)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn the_bridge_answers_as_the_agent_and_only_with_its_rights() {
    let (srv, _home, spaces, space_id) = setup().await;
    let p = spaces.persistent();
    let rec = p
        .create(AgentSpec {
            name: "ada".into(),
            harness: "claude-code".into(),
            space: space_id.clone(),
            ..Default::default()
        })
        .unwrap();
    // Another agent's home the bridge must not reach.
    spaces
        .extension::<cua_spaces_ext::DriveExtension>()
        .unwrap()
        .drive()
        .session(cua_volume::Context::user())
        .write(
            "agents/bob/secret-plan.md",
            b"bob's".to_vec(),
            cua_volume::Condition::None,
        )
        .await
        .unwrap();

    let space = spaces.space(&space_id).await.unwrap();
    let guest = space.spacesd().unwrap().clone();
    let server = bridge::server(&spaces, p.clone(), &rec, "run-00000001");
    let mut state = bridge::BridgeState::default();
    let pipe_in = format!("{RUN_DIR}/bridge/1-7.in");
    let pipe_out = format!("{RUN_DIR}/bridge/1-7.out");

    let mut requests = String::new();
    requests.push_str(&rpc(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18"}),
    ));
    requests.push_str(&rpc(2, "tools/list", json!({})));
    requests.push_str(&call(
        3,
        "notify_user",
        json!({"title": "Your research is ready", "body": "3 papers"}),
    ));
    requests.push_str(&call(
        4,
        "volume_write",
        json!({"path": "agents/ada/outputs/report.md", "content": "# Report"}),
    ));
    requests.push_str(&call(
        5,
        "volume_read",
        json!({"path": "agents/bob/secret-plan.md"}),
    ));
    requests.push_str(&call(
        6,
        "computer_call",
        json!({"machine": space_id, "tool": "screenshot"}),
    ));
    requests.push_str(&call(
        7,
        "space_bash",
        json!({"space": space_id, "command": "id"}),
    ));
    // Opening an app is for the agent's own children: its own Space is refused, in plain words.
    requests.push_str(&call(
        9,
        "launch_space_app",
        json!({"space": space_id, "app": "Firefox"}),
    ));
    // Half a line: not answered until its newline arrives.
    requests.push_str("{\"jsonrpc\":\"2.0\",\"id\":8,");
    srv.state.put_file(&pipe_in, requests.into_bytes());
    srv.state.put_file(&pipe_out, vec![]);

    let n = bridge::pump(&guest, RUN_DIR, &mut state, &server)
        .await
        .unwrap();
    assert_eq!(n, 8, "eight complete requests");
    let lines = answers(&srv, &pipe_out, 8).await;
    let refused = by_id(&lines, 9);
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(
        refused["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not a child Space of yours"),
        "{refused}"
    );

    let init = by_id(&lines, 1);
    assert_eq!(init["result"]["serverInfo"]["name"], "cua-agent");
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("notify_user")
    );
    let names: Vec<String> = by_id(&lines, 2)["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"notify_user".to_string()), "{names:?}");
    assert!(names.contains(&"volume_write".to_string()), "{names:?}");
    // Showing a child's window is a host tool: a home whose image carries an older `cua` has it too.
    for t in [
        "stream_space_window",
        "list_space_windows",
        "launch_space_app",
    ] {
        assert!(names.contains(&t.to_string()), "{t} in {names:?}");
    }
    assert!(
        !names
            .iter()
            .any(|n| n == "space_bash" || n == "create_space"),
        "the host's own Spaces tools never reach an agent: {names:?}"
    );

    assert_eq!(by_id(&lines, 3)["result"]["isError"], false);
    let feed = p.feed().list(false, None).unwrap();
    assert_eq!(feed.len(), 1);
    assert_eq!(feed[0].agent.as_deref(), Some("ada"));
    assert_eq!(feed[0].title, "Your research is ready");
    assert_eq!(feed[0].run_id.as_deref(), Some("run-00000001"));

    assert_eq!(by_id(&lines, 4)["result"]["isError"], false, "{lines:?}");
    let (bytes, _) = spaces
        .extension::<cua_spaces_ext::DriveExtension>()
        .unwrap()
        .drive()
        .session(cua_volume::Context::user())
        .read("agents/ada/outputs/report.md", None)
        .await
        .unwrap();
    assert_eq!(bytes, b"# Report");

    let denied = by_id(&lines, 5);
    assert_eq!(denied["result"]["isError"], true);
    assert_eq!(
        denied["result"]["structuredContent"]["error"]["kind"],
        "forbidden"
    );
    let no_grant = by_id(&lines, 6);
    assert_eq!(
        no_grant["result"]["structuredContent"]["error"]["kind"],
        "forbidden"
    );
    assert_eq!(
        by_id(&lines, 7)["error"]["code"],
        -32601,
        "unknown to the agent"
    );

    // Nothing new: nothing dispatched. The rest of the half line arrives.
    assert_eq!(
        bridge::pump(&guest, RUN_DIR, &mut state, &server)
            .await
            .unwrap(),
        0
    );
    let mut more = srv.state.file(&pipe_in).unwrap();
    more.extend_from_slice(b"\"method\":\"ping\"}\n");
    srv.state.put_file(&pipe_in, more);
    assert_eq!(
        bridge::pump(&guest, RUN_DIR, &mut state, &server)
            .await
            .unwrap(),
        1
    );
    let lines = answers(&srv, &pipe_out, 9).await;
    assert_eq!(by_id(&lines, 8)["result"], json!({}));

    // Refusals are in the computer-access audit, attributed to the agent.
    let (events, verdict) = p.access().audit().tail(10).unwrap();
    assert!(verdict.is_ok());
    assert!(
        events
            .iter()
            .any(|e| e.action == "denied" && e.principal == "agent:ada")
    );
}

/// An agent named ada with its bridge server and the Space's channel.
async fn ada(
    spaces: &Spaces,
    space_id: &str,
) -> (
    cua_spaces_ext::persistent::Persistent,
    cua_spacesd_client::SpacesdClient,
    cua_spaces::mcp::McpServer,
) {
    let p = spaces.persistent();
    let rec = p
        .create(AgentSpec {
            name: "ada".into(),
            harness: "claude-code".into(),
            space: space_id.into(),
            ..Default::default()
        })
        .unwrap();
    let space = spaces.space(space_id).await.unwrap();
    let guest = space.spacesd().unwrap().clone();
    let server = bridge::server(spaces, p.clone(), &rec, "run-00000001");
    (p, guest, server)
}

#[tokio::test]
async fn the_end_of_a_line_that_was_too_long_is_not_a_request() {
    let (srv, _home, spaces, space_id) = setup().await;
    let (p, guest, server) = ada(&spaces, &space_id).await;
    let pipe_in = format!("{RUN_DIR}/bridge/long.in");
    let pipe_out = format!("{RUN_DIR}/bridge/long.out");
    // One line: 17 MiB of text that ends in what looks like a call.
    let mut line = vec![b' '; 17 * 1024 * 1024];
    line[0] = b'x';
    srv.state.put_file(&pipe_in, line.clone());
    srv.state.put_file(&pipe_out, vec![]);
    let mut state = bridge::BridgeState::default();
    for _ in 0..3 {
        bridge::pump(&guest, RUN_DIR, &mut state, &server)
            .await
            .unwrap();
    }
    line.extend(call(1, "notify_user", json!({"title": "Smuggled", "body": "x"})).into_bytes());
    line.extend(rpc(2, "ping", json!({})).into_bytes());
    srv.state.put_file(&pipe_in, line);
    for _ in 0..3 {
        bridge::pump(&guest, RUN_DIR, &mut state, &server)
            .await
            .unwrap();
    }
    let replies = answers(&srv, &pipe_out, 2).await;
    assert_eq!(by_id(&replies, 2)["result"], json!({}));
    let refused = replies.iter().find(|r| r["id"].is_null()).unwrap();
    assert_eq!(refused["error"]["code"], -32700, "{refused}");
    assert!(p.feed().list(false, None).unwrap().is_empty());
}

#[tokio::test]
async fn a_flood_of_calls_is_answered_a_bounded_number_at_a_time() {
    const CALLS: usize = 2000;
    let (srv, _home, spaces, space_id) = setup().await;
    let (_p, guest, server) = ada(&spaces, &space_id).await;
    let pipe_in = format!("{RUN_DIR}/bridge/flood.in");
    let pipe_out = format!("{RUN_DIR}/bridge/flood.out");
    let flood: String = (0..CALLS as u64)
        .map(|i| rpc(i, "ping", json!({})))
        .collect();
    srv.state.put_file(&pipe_in, flood.into_bytes());
    srv.state.put_file(&pipe_out, vec![]);
    srv.state
        .put_file(&format!("{RUN_DIR}/bridge/flood.closed"), vec![]);
    let mut state = bridge::BridgeState::default();
    let first = bridge::pump(&guest, RUN_DIR, &mut state, &server)
        .await
        .unwrap();
    assert!(first <= 512, "{first} calls at once");
    // The rest follow, each once, and only then is the closed pipe removed.
    let mut total = first;
    let deadline = Instant::now() + Duration::from_secs(60);
    while srv.state.file(&pipe_in).is_some() {
        assert!(Instant::now() < deadline, "{total} of {CALLS} answered");
        if total == CALLS {
            answers(&srv, &pipe_out, CALLS).await;
        }
        total += bridge::pump(&guest, RUN_DIR, &mut state, &server)
            .await
            .unwrap();
    }
    assert_eq!(total, CALLS);
}

#[tokio::test]
async fn a_long_pipe_is_read_in_parts_and_a_restart_replays_none_of_it() {
    const CALLS: u64 = 40;
    let (srv, _home, spaces, space_id) = setup().await;
    let (_p, guest, server) = ada(&spaces, &space_id).await;
    let pipe_in = format!("{RUN_DIR}/bridge/parts.in");
    let pipe_out = format!("{RUN_DIR}/bridge/parts.out");
    let padding = "x".repeat(1024 * 1024);
    let requests: String = (0..CALLS)
        .map(|i| rpc(i, "ping", json!({"padding": padding})))
        .collect();
    srv.state.put_file(&pipe_in, requests.into_bytes());
    srv.state.put_file(&pipe_out, vec![]);
    let mut state = bridge::BridgeState::default();
    let mut total = 0;
    for _ in 0..8 {
        let n = bridge::pump(&guest, RUN_DIR, &mut state, &server)
            .await
            .unwrap();
        assert!(n <= 16, "{n} MiB read in one pass");
        total += n as u64;
    }
    assert_eq!(total, CALLS);
    answers(&srv, &pipe_out, CALLS as usize).await;
    // The answers were read with the first part; they count for all of them.
    let mut restarted = bridge::BridgeState::default();
    for _ in 0..8 {
        let n = bridge::pump(&guest, RUN_DIR, &mut restarted, &server)
            .await
            .unwrap();
        assert_eq!(n, 0, "an answered call ran again");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn what_an_agent_leaves_on_this_computer_is_its_owners_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_srv, home, spaces, space_id) = setup().await;
    let (_p, _guest, server) = ada(&spaces, &space_id).await;
    let posted = server
        .call(
            "thread_post",
            json!({"space": space_id, "text": "Private words."}),
        )
        .await;
    cua_spaces::extension::outcome_json(posted).unwrap();
    let mut loose = vec![];
    let mut dirs = vec![home.path().join("persistent"), home.path().join("threads")];
    while let Some(dir) = dirs.pop() {
        for path in std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
            .map(|e| e.unwrap().path())
            .chain([dir.clone()])
        {
            let meta = std::fs::metadata(&path).unwrap();
            if meta.permissions().mode() & 0o077 != 0 {
                loose.push(path.clone());
            }
            if meta.is_dir() && path != dir {
                dirs.push(path);
            }
        }
    }
    assert!(loose.is_empty(), "others can read {loose:?}");
}
