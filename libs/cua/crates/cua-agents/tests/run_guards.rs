//! A run's files on the computer, through the public agent API: its result
//! comes from the end of a long log, an attachment is never replaced, a run
//! id is never a path, and a repository's credentials are not kept.

use cua_agents::{Agents, Attachment, RunOptions};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use cua_spacesd_client::{ConnectOptions, SpacesdClient};
use serde_json::{Value, json};

async fn agents(server: &MockServer) -> Agents {
    let guest = SpacesdClient::connect(ConnectOptions::parse(&server.url()).unwrap())
        .await
        .unwrap();
    Agents::new(guest).await.unwrap()
}

fn options(files: Vec<Attachment>) -> RunOptions {
    RunOptions {
        install: Some(false),
        skills: Some(false),
        sandbox_mcp: Some(false),
        env: [("ANTHROPIC_API_KEY".to_string(), "k".to_string())].into(),
        files,
        ..Default::default()
    }
}

fn file(name: &str, text: &str) -> Attachment {
    Attachment {
        name: name.into(),
        bytes: text.into(),
    }
}

#[tokio::test]
async fn the_result_of_a_long_run_is_its_last_turns() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let dir = agents.run_dir("run-1");
    let meta = json!({"run_id": "run-1", "harness": "goose", "prompt": "hi", "cwd": "/w",
        "created_at": 1.0});
    server
        .state
        .put_file(&format!("{dir}/meta.json"), meta.to_string().into());
    server.state.put_file(
        &format!("{dir}/state.json"),
        br#"{"status":"idle","turn":2}"#.to_vec(),
    );
    let mut log = String::new();
    let mut seq = 0;
    let mut say = |turn: u32, text: &str| {
        seq += 2;
        let said = json!({"seq": seq - 1, "turn": turn, "type": "update", "update":
            {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}});
        let end = json!({"seq": seq, "turn": turn, "type": "turn_ended", "stopReason": "end_turn"});
        log.push_str(&format!("{said}\n{end}\n"));
    };
    let pad = "x".repeat(30_000);
    for _ in 0..350 {
        say(1, &pad);
    }
    say(2, "the answer");
    assert!(log.len() > 10 * 1024 * 1024);
    server
        .state
        .put_file(&format!("{dir}/events.jsonl"), log.into());
    let r = agents.result("run-1").await.unwrap();
    assert_eq!((r.turn, r.text.as_str()), (2, "the answer"));
}

#[tokio::test]
async fn files_of_the_same_name_are_all_kept() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let run = agents
        .start(
            "claude-code",
            "look",
            options(vec![file("image.png", "one"), file("image.png", "two")]),
        )
        .await
        .unwrap();
    agents
        .send(&run.run_id, "and this", vec![file("image.png", "three")])
        .await
        .unwrap();
    let mut kept: Vec<String> = server
        .state
        .files()
        .into_iter()
        .filter(|(p, _)| p.starts_with(&format!("{}/attachments/", run.run_dir)))
        .map(|(p, b)| {
            assert!(p.ends_with("/image.png"), "{p}");
            String::from_utf8(b).unwrap()
        })
        .collect();
    kept.sort();
    assert_eq!(kept, ["one", "three", "two"]);
    // The first one is where it always was.
    let first = server
        .state
        .file(&format!("{}/attachments/image.png", run.run_dir));
    assert_eq!(first.as_deref(), Some(b"one".as_slice()));
}

#[tokio::test]
async fn a_run_id_that_is_a_path_is_not_driven_again() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let outside = format!("{}/run.json", agents.run_dir("../elsewhere"));
    let run = br#"{"durable":{"epoch":1}}"#.to_vec();
    server.state.put_file(&outside, run.clone());
    let e = agents.redrive("../elsewhere", 2).await.unwrap_err();
    assert!(matches!(e, cua_agents::Error::Invalid(_)), "{e}");
    assert_eq!(server.state.file(&outside), Some(run));
}

#[tokio::test]
async fn a_runs_record_does_not_keep_the_repos_credentials() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let mut opts = options(vec![]);
    opts.repo = Some("https://x:tok-secret@git.example/o/r".into());
    let run = agents.start("claude-code", "fix it", opts).await.unwrap();
    let meta = server.state.file(&format!("{}/meta.json", run.run_dir));
    let meta: Value = serde_json::from_slice(&meta.unwrap()).unwrap();
    assert_eq!(meta["repo"], "https://git.example/o/r");
}
