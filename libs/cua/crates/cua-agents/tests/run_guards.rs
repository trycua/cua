//! A run's files on the computer, through the public agent API: its result
//! comes from the end of a long log, an attachment is never replaced, a run
//! id is never a path, and a repository's credentials are not kept.

use cua_agents::{Agents, Attachment, RunOptions, RunStatus};
use cua_spacesd_client::testing::{Fault, FaultProxy, MockAuth, MockServer};
use cua_spacesd_client::{Command, ConnectOptions, RetryPolicy, SpacesdClient, pb};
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

/// The script the computer is sent, run here: Linux and macOS have different
/// `find`s.
#[cfg(unix)]
#[tokio::test]
async fn the_artifacts_script_lists_changed_files_on_this_system() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let dir = agents.run_dir("run-1");
    let here = tempfile::tempdir().unwrap();
    let (cwd, run) = (here.path().join("work dir"), here.path().join("run"));
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let meta = json!({"run_id": "run-1", "harness": "goose", "prompt": "hi", "cwd": cwd,
        "created_at": 1.0})
    .to_string();
    server
        .state
        .put_file(&format!("{dir}/meta.json"), meta.clone().into());
    server.state.put_file(
        &format!("{dir}/state.json"),
        br#"{"status":"idle","turn":1}"#.to_vec(),
    );
    // The mock computer runs nothing; it keeps what it was asked to run.
    let _ = agents.artifacts("run-1").await;
    let script = server
        .state
        .started_processes()
        .into_iter()
        .filter_map(|p| p.config)
        .flat_map(|c| c.args)
        .find(|a| a.contains("-newer"))
        .expect("the script")
        .replace(&dir, run.to_str().unwrap());
    let meta_file = std::fs::File::create(run.join("meta.json")).unwrap();
    meta_file
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
        .unwrap();
    std::fs::write(cwd.join("a b.txt"), "hello").unwrap();
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", &script])
        .output()
        .unwrap();
    let out = String::from_utf8(out.stdout).unwrap();
    let row: Vec<&str> = out.trim_end().split('\t').collect();
    assert_eq!(row.len(), 3, "size, time and path: {out:?}");
    assert_eq!(row[0], "5");
    assert!(row[1].parse::<f64>().unwrap() > 1e9, "{out:?}");
    assert_eq!(row[2], cwd.join("a b.txt").to_str().unwrap());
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

/// A run's files as [`Agents::start`] leaves them, with `state` as its state.
fn put_run(server: &MockServer, agents: &Agents, state: Vec<u8>) -> String {
    let dir = agents.run_dir("run-1");
    let meta = json!({"run_id": "run-1", "harness": "goose", "prompt": "hi", "cwd": "/w",
        "created_at": 1.0});
    server
        .state
        .put_file(&format!("{dir}/meta.json"), meta.to_string().into());
    server.state.put_file(&format!("{dir}/state.json"), state);
    dir
}

/// A process that holds the run's tag, as its runner does.
fn runner() -> Command {
    Command::new("sleep").arg("600000").tag("cua-agent/run-1")
}

#[tokio::test]
async fn a_huge_state_file_is_not_read_into_memory() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let mut state = br#"{"status":"idle","turn":2,"pad":""#.to_vec();
    state.resize(17 * 1024 * 1024, b'x');
    state.extend_from_slice(b"\"}");
    put_run(&server, &agents, state);
    let s = agents.status("run-1").await.unwrap();
    assert_eq!(s.status, RunStatus::Unknown);
    assert!(s.reason.contains("is over 16 MB"), "{}", s.reason);
    // It can still be stopped and removed.
    agents.guest().spawn(runner()).await.unwrap().detach();
    agents.remove("run-1").await.unwrap();
    assert!(
        server
            .state
            .last_pid()
            .is_some_and(|p| server.state.process_end(p).is_some())
    );
    assert!(server.state.files().is_empty());
}

#[tokio::test]
async fn an_install_that_never_stops_reporting_keeps_only_the_newest_reports() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let line = |n: u32| {
        format!(
            "CUA_PROGRESS {}\n",
            json!({"id": "node", "phase": "download", "detail": n.to_string()})
        )
    };
    let flood: String = (0..5000).map(line).collect();
    server
        .state
        .canned_output
        .lock()
        .unwrap()
        .push(("node".into(), flood));
    let mut told = 0;
    let kept = agents.ensure(&["node"], |_| told += 1).await.unwrap();
    assert_eq!(told, 5000);
    assert_eq!(kept.len(), 1000);
    assert_eq!(kept.last().unwrap().detail, "4999");
}

#[tokio::test]
async fn a_run_that_could_not_start_leaves_no_credentials_behind() {
    let server = MockServer::start(MockAuth::default()).await;
    let quick = ConnectOptions::parse(&server.url())
        .unwrap()
        .start_timeout(std::time::Duration::from_secs(1));
    let guest = SpacesdClient::connect(quick).await.unwrap();
    let agents = Agents::new(guest).await.unwrap();
    // Once the credentials are written, no process starts any more.
    let state = server.state.clone();
    let watch = tokio::spawn(async move {
        while !state
            .files()
            .iter()
            .any(|(p, _)| p.ends_with("/secrets.json"))
        {
            tokio::task::yield_now().await;
        }
        state
            .silent_start
            .store(true, std::sync::atomic::Ordering::Relaxed);
    });
    agents
        .start(
            "claude-code",
            "look",
            options(vec![file("notes.txt", "one")]),
        )
        .await
        .unwrap_err();
    watch.await.unwrap();
    let left: Vec<String> = server
        .state
        .files()
        .into_iter()
        .map(|(p, _)| p)
        .filter(|p| p.contains("/.cua/agents/run-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn a_message_sent_as_another_restarts_the_run_is_accepted() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let dir = put_run(
        &server,
        &agents,
        br#"{"status":"exited","turn":1}"#.to_vec(),
    );
    let before = agents.status("run-1").await.unwrap();
    assert_eq!(before.alive, Some(false));
    // The other message's restart comes in between.
    put_run(
        &server,
        &agents,
        br#"{"status":"starting","turn":1}"#.to_vec(),
    );
    agents.guest().spawn(runner()).await.unwrap().detach();
    agents
        .send_after("run-1", "and this", vec![], &before, None)
        .await
        .unwrap();
    let inbox = format!("{dir}/inbox/");
    let waiting = server.state.files();
    assert_eq!(
        waiting
            .iter()
            .filter(|(p, _)| p.starts_with(&inbox))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_message_sent_while_the_runner_is_stopping_restarts_the_run() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    // It waited for a message, and ends as this one is sent.
    let dir = put_run(&server, &agents, br#"{"status":"idle","turn":1}"#.to_vec());
    agents.guest().spawn(runner()).await.unwrap().detach();
    let old = server.state.last_pid().unwrap();
    let before = agents.status("run-1").await.unwrap();
    assert_eq!(before.alive, Some(true));
    put_run(
        &server,
        &agents,
        br#"{"status":"exited","turn":1,"sessionId":"s"}"#.to_vec(),
    );
    let guest = agents.guest().clone();
    let gone = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        guest
            .process()
            .signal_process(pb::SignalProcessRequest {
                process: Some(pb::ProcessSelector {
                    selector: Some(pb::process_selector::Selector::Tag(
                        "cua-agent/run-1".into(),
                    )),
                }),
                signal: pb::Signal::Kill as i32,
                process_group: true,
            })
            .await
            .unwrap();
    });
    agents
        .send_after("run-1", "and this", vec![], &before, None)
        .await
        .unwrap();
    gone.await.unwrap();
    // The tag has one process at a time: a new one means the old one is gone.
    assert_ne!(server.state.last_pid(), Some(old), "no new runner");
    let state = server.state.file(&format!("{dir}/state.json")).unwrap();
    let state: Value = serde_json::from_slice(&state).unwrap();
    assert_eq!(
        (&state["status"], &state["sessionId"]),
        (&json!("starting"), &json!("s"))
    );
}

#[tokio::test]
async fn a_state_file_that_is_not_an_object_does_not_stop_a_message() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    put_run(&server, &agents, br#"{"status":"failed"}"#.to_vec());
    let before = agents.status("run-1").await.unwrap();
    // The computer rewrites it after it was read.
    put_run(&server, &agents, b"[]".to_vec());
    agents
        .send_after("run-1", "again", vec![], &before, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_run_stopped_before_it_reads_its_inbox_keeps_no_stop_for_the_next_start() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let dir = put_run(&server, &agents, br#"{"status":"installing"}"#.to_vec());
    agents.guest().spawn(runner()).await.unwrap().detach();
    let s = agents.stop("run-1").await.unwrap();
    assert_eq!(s.alive, Some(false));
    let left: Vec<String> = server.state.files().into_iter().map(|(p, _)| p).collect();
    let inbox = format!("{dir}/inbox/");
    assert!(!left.iter().any(|p| p.starts_with(&inbox)), "{left:?}");
}

#[tokio::test]
async fn a_run_that_does_not_stop_is_not_removed() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let dir = put_run(
        &server,
        &agents,
        br#"{"status":"running","turn":1}"#.to_vec(),
    );
    let guest = agents.guest().clone();
    guest.spawn(runner()).await.unwrap().detach();
    // Whatever ends it, it is there again at once.
    let back = tokio::spawn(async move {
        loop {
            if let Ok(h) = guest.spawn(runner()).await {
                h.detach();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    });
    let e = agents.remove("run-1").await.unwrap_err();
    back.abort();
    assert!(e.to_string().contains("did not stop"), "{e}");
    assert!(server.state.file(&format!("{dir}/meta.json")).is_some());
}

/// Agents over a link that can fail, on a client that gives up at once.
async fn agents_over(link: &FaultProxy) -> Agents {
    let mut opts = ConnectOptions::parse(&link.url()).unwrap();
    opts.retry = RetryPolicy {
        max_attempts: 1,
        ..Default::default()
    };
    let guest = SpacesdClient::connect(opts).await.unwrap();
    Agents::new(guest).await.unwrap()
}

#[tokio::test]
async fn a_lost_connection_does_not_end_a_wait_while_the_agent_works() {
    let server = MockServer::start(MockAuth::default()).await;
    let link = FaultProxy::start(server.addr).await;
    let agents = agents_over(&link).await;
    let dir = put_run(
        &server,
        &agents,
        br#"{"status":"running","turn":1}"#.to_vec(),
    );
    agents.guest().spawn(runner()).await.unwrap().detach();
    let waiting = {
        let agents = agents.clone();
        tokio::spawn(async move {
            agents
                .wait("run-1", std::time::Duration::from_secs(30))
                .await
        })
    };
    let pause = |ms| tokio::time::sleep(std::time::Duration::from_millis(ms));
    pause(300).await;
    link.set(Fault::Reset);
    pause(2500).await;
    assert!(!waiting.is_finished(), "the wait ended with the connection");
    link.set(Fault::Pass);
    pause(1500).await;
    assert!(!waiting.is_finished(), "the agent still works");
    let said = json!({"seq": 1, "turn": 1, "type": "update", "update":
        {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "done"}}});
    server
        .state
        .put_file(&format!("{dir}/events.jsonl"), format!("{said}\n").into());
    put_run(&server, &agents, br#"{"status":"idle","turn":1}"#.to_vec());
    let r = waiting.await.unwrap().unwrap();
    assert_eq!((r.status, r.text.as_str()), (RunStatus::Idle, "done"));
}

/// What a run's agent said in `turn`, as its event log has it.
fn said(turn: u32, text: &str) -> String {
    let said = json!({"seq": turn, "turn": turn, "type": "update", "update":
        {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}});
    format!("{said}\n")
}

#[tokio::test]
async fn a_wait_after_a_message_returns_the_answer_to_it() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let dir = put_run(&server, &agents, br#"{"status":"idle","turn":1}"#.to_vec());
    let events = format!("{dir}/events.jsonl");
    server.state.put_file(&events, said(1, "one").into());
    agents.guest().spawn(runner()).await.unwrap().detach();
    // The runner looks at its inbox every 200 ms.
    let inbox = format!("{dir}/inbox/");
    let (state, guest) = (server.state.clone(), agents.guest().clone());
    let runner = tokio::spawn(async move {
        let pause = |ms| tokio::time::sleep(std::time::Duration::from_millis(ms));
        let message = loop {
            let files = state.files();
            if let Some((path, _)) = files.into_iter().find(|(p, _)| p.starts_with(&inbox)) {
                break path;
            }
            pause(10).await;
        };
        pause(200).await;
        let status = |s: &str| json!({"status": s, "turn": 2}).to_string().into();
        state.put_file(&format!("{dir}/state.json"), status("running"));
        guest.remove(&message, false).await.unwrap();
        pause(200).await;
        state.put_file(&events, (said(1, "one") + &said(2, "two")).into());
        state.put_file(&format!("{dir}/state.json"), status("idle"));
    });
    agents.send("run-1", "and two?", vec![]).await.unwrap();
    let r = agents
        .wait("run-1", std::time::Duration::from_secs(30))
        .await
        .unwrap();
    runner.await.unwrap();
    assert_eq!((r.turn, r.text.as_str()), (2, "two"));
}

#[tokio::test]
async fn a_wait_on_a_run_that_cannot_be_read_fails() {
    let server = MockServer::start(MockAuth::default()).await;
    let agents = agents(&server).await;
    let dir = put_run(&server, &agents, vec![b'x'; 17 * 1024 * 1024]);
    server
        .state
        .put_file(&format!("{dir}/events.jsonl"), b"".to_vec());
    let e = agents
        .wait("run-1", std::time::Duration::from_secs(30))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("is over 16 MB"), "{e}");
}
