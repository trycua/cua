//! Apps refresh a computer's agent runs on their own (`agent_list`,
//! `Space::agent_runs`). Connecting and listing must start nothing there:
//! a computer counts a started process as someone connected to it.
#![cfg(all(feature = "spaces-agents", feature = "mcp"))]

use cua_spaces::Spaces;
use cua_spaces::mcp::McpServer;
use cua_spacesd_client::pb::AgentRunRecord;
use cua_spacesd_client::testing::{MockAuth, MockServer};
use serde_json::{Value, json};

#[tokio::test]
async fn listing_agent_runs_starts_nothing_on_the_computer() {
    let computer = MockServer::start(MockAuth::default()).await;
    let meta = json!({"run_id": "run-1", "harness": "goose", "prompt": "hi", "cwd": "/w",
        "created_at": 1.0});
    *computer.state.agent_runs.lock().unwrap() = Some(vec![AgentRunRecord {
        run_id: "run-1".into(),
        meta_json: meta.to_string().into(),
        state_json: br#"{"status":"idle"}"#.to_vec(),
        alive: true,
    }]);
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder().home(home.path()).build();
    let id = spaces.add(&computer.url(), None, None).await.unwrap().id;
    let space = spaces.space(&id).await.unwrap();

    let out = McpServer::new(spaces)
        .call("agent_list", json!({"space": id}))
        .await;
    assert!(!out.is_error, "{out:?}");
    let listed: Value = serde_json::from_str(out.content[0]["text"].as_str().unwrap()).unwrap();
    let runs = &listed["runs"];
    assert_eq!(runs[0]["run_id"], "run-1", "{runs}");
    assert_eq!(runs[0]["accepts_message"], true, "{runs}");
    assert_eq!(space.agent_runs().await.unwrap().len(), 1);

    let started = computer.state.started_processes();
    assert!(started.is_empty(), "{started:?}");
}
