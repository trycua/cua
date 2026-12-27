//! Listing runs starts nothing on the computer when its cua-spacesd serves
//! `AgentRunsService`, and still works on one that does not.

use cua_agents::{Agents, RunInfo, RunStatus};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use cua_spacesd_client::{ConnectOptions, SpacesdClient, pb};
use serde_json::json;

async fn guest(server: &MockServer) -> SpacesdClient {
    SpacesdClient::connect(ConnectOptions::parse(&server.url()).unwrap())
        .await
        .unwrap()
}

fn meta(run_id: &str, created_at: f64) -> String {
    json!({"run_id": run_id, "harness": "goose", "prompt": "hi", "cwd": "/w",
        "created_at": created_at})
    .to_string()
}

fn record(run_id: &str, meta: &str, state: &str, alive: bool) -> pb::AgentRunRecord {
    pb::AgentRunRecord {
        run_id: run_id.into(),
        meta_json: meta.into(),
        state_json: state.into(),
        alive,
    }
}

fn seen(runs: &[RunInfo]) -> Vec<(&str, RunStatus, Option<bool>)> {
    runs.iter()
        .map(|r| (r.run_id.as_str(), r.status, r.alive))
        .collect()
}

#[tokio::test]
async fn the_read_only_call_lists_every_page_and_starts_nothing() {
    let server = MockServer::start(MockAuth::default()).await;
    *server.state.agent_runs.lock().unwrap() = Some(vec![
        record("run-1", &meta("run-1", 1.0), r#"{"status":"idle"}"#, true),
        record("run-2", "not json", "", false),
        record(
            "run-3",
            &meta("run-3", 3.0),
            r#"{"status":"running"}"#,
            true,
        ),
        record("run-4", &meta("run-4", 2.0), "", false),
    ]);
    let guest = guest(&server).await;
    let runs = Agents::list_on(&guest).await.unwrap();
    assert_eq!(
        seen(&runs),
        [
            ("run-3", RunStatus::Running, Some(true)),
            ("run-4", RunStatus::Crashed, Some(false)),
            ("run-1", RunStatus::Idle, Some(true)),
        ],
        "newest first, unreadable records left out"
    );
    assert!(server.state.started_processes().is_empty());

    // An open runner lists the same way: only opening it ran commands.
    let agents = Agents::new(guest).await.unwrap();
    let opened = server.state.started_processes().len();
    assert_eq!(agents.list().await.unwrap(), runs);
    assert_eq!(server.state.started_processes().len(), opened);
}

#[tokio::test]
async fn an_older_spacesd_is_listed_through_the_shell() {
    let server = MockServer::start(MockAuth::default()).await;
    let rs = "\x1e--cua--\x1e";
    server.state.canned_output.lock().unwrap().push((
        "/run-*/".into(),
        format!(
            "{}{rs}{{\"status\":\"exited\"}}{rs}{}{rs}{rs}",
            meta("run-1", 1.0),
            meta("run-2", 2.0)
        ),
    ));
    let guest = guest(&server).await;
    let runs = Agents::list_on(&guest).await.unwrap();
    assert_eq!(
        seen(&runs),
        [
            ("run-2", RunStatus::Crashed, Some(false)),
            ("run-1", RunStatus::Idle, Some(false)),
        ]
    );
    let agents = Agents::new(guest).await.unwrap();
    assert_eq!(agents.list().await.unwrap(), runs);
}

#[tokio::test]
async fn any_other_failure_is_reported_and_never_falls_back() {
    let server = MockServer::start(MockAuth {
        token: Some("right".into()),
        ..MockAuth::default()
    })
    .await;
    let options = ConnectOptions::parse(&server.url())
        .unwrap()
        .token("wrong")
        .probe(false);
    let guest = SpacesdClient::connect(options).await.unwrap();
    let error = Agents::list_on(&guest).await.unwrap_err();
    assert!(
        matches!(
            error,
            cua_agents::Error::Client(cua_spacesd_client::Error::Unauthenticated(_))
        ),
        "{error:?}"
    );
    assert!(server.state.started_processes().is_empty());
}
