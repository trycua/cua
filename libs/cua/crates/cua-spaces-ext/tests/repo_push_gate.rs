// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `repo_push` is part of Ask first, which is always on. Against the in-process spacesd mock the
//! agent is offered the tool. Nothing runs in a guest.

use cua_spaces::Spaces;
use cua_spaces_ext::SpacesPersistent as _;
use cua_spaces_ext::persistent::{AgentSpec, bridge};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use serde_json::{Value, json};

const TOKEN: &str = "repo-push-gate-token-0123456789";

async fn bridge_for_ada() -> (MockServer, tempfile::TempDir, cua_spaces::mcp::McpServer) {
    let (srv, home, server, _) = bridge_and_spaces().await;
    (srv, home, server)
}

async fn bridge_and_spaces() -> (
    MockServer,
    tempfile::TempDir,
    cua_spaces::mcp::McpServer,
    Spaces,
) {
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
            Some("gate".into()),
        )
        .await
        .unwrap();
    let p = spaces.persistent();
    let rec = p
        .create(AgentSpec {
            name: "ada".into(),
            harness: "claude-code".into(),
            space: info.id,
            ..Default::default()
        })
        .unwrap();
    let server = bridge::server(&spaces, p.clone(), &rec, "run-00000001");
    (srv, home, server, spaces)
}

async fn rpc(server: &cua_spaces::mcp::McpServer, method: &str, params: Value) -> Value {
    server
        .handle(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await
        .expect("an answer")
}

fn names(listing: &Value) -> Vec<String> {
    listing["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_agent_is_offered_repo_push() {
    let (_srv, _home, server) = bridge_for_ada().await;
    let listing = rpc(&server, "tools/list", json!({})).await;
    let tools = names(&listing);
    assert!(tools.iter().any(|t| t == "repo_push"), "{tools:?}");
    // The tool says the user can say no and that the agent holds no access.
    let t = listing["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "repo_push")
        .unwrap();
    let d = t["description"].as_str().unwrap();
    assert!(d.contains("you hold no GitHub access"), "{d}");
}

/// The repository is read before the person is asked, so an agent names only
/// its own Space or one it made: nothing runs in any other.
#[tokio::test]
async fn repo_push_does_not_read_another_space() {
    let (_srv, _home, server, spaces) = bridge_and_spaces().await;
    let other = MockServer::start(MockAuth {
        token: Some(TOKEN.into()),
        ..Default::default()
    })
    .await;
    let ran: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen = ran.clone();
    *other.state.script_handler.lock().unwrap() =
        Some(std::sync::Arc::new(move |_: &_, line: &str| {
            seen.lock().unwrap().push(line.to_string());
            None
        }));
    let info = spaces
        .add(
            &format!("http://{}", other.addr),
            Some(TOKEN.into()),
            Some("private".into()),
        )
        .await
        .unwrap();
    for from in ["private", info.id.as_str()] {
        ran.lock().unwrap().clear();
        let out = rpc(
            &server,
            "tools/call",
            json!({"name": "repo_push", "arguments": {
                "repo": "acme/shop", "branch": "fix", "path": "/home/cua/shop",
                "from_space": from}}),
        )
        .await;
        assert_eq!(out["result"]["isError"], true, "{out}");
        assert_eq!(
            ran.lock()
                .unwrap()
                .iter()
                .filter(|l| l.contains("/home/cua/shop"))
                .count(),
            0,
            "the repository of another Space was read"
        );
        assert!(
            out.to_string().contains("is not a child Space of yours"),
            "{out}"
        );
    }
}
