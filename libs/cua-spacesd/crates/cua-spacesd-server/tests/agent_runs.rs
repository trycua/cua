// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `AgentRunsService` over a real server: an app that polls the runs reads
//! them accurately and never shows as someone connected; a command does.
#![cfg(unix)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cua_host::access::{self, AccessKind};
use cua_proto::env::v1::*;
use cua_spacesd_client::{Command, ConnectOptions, Error, SpacesdClient, TransportPreference};
use cua_spacesd_server::{ServerBuilder, ServerConfig, ServerContext};

struct Fixture {
    ctx: ServerContext,
    url: String,
    home: tempfile::TempDir,
    _data: tempfile::TempDir,
}

impl Fixture {
    async fn start() -> Self {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let config = ServerConfig {
            data_dir: data.path().to_path_buf(),
            shutdown_grace: Duration::from_secs(1),
            access_log: true,
            ..ServerConfig::default()
        };
        let ctx = ServerContext::new(config, Some("s3cret".into()));
        // The home every process of this server gets.
        ctx.update_init(|init| {
            init.env
                .insert("HOME".into(), home.path().display().to_string())
        });
        let server = ServerBuilder::new(ctx.clone()).build();
        let addr = cua_spacesd_server::spawn_local(server).await.unwrap();
        Self {
            ctx,
            url: format!("http://{addr}"),
            home,
            _data: data,
        }
    }

    async fn client(&self, transport: TransportPreference) -> SpacesdClient {
        self.client_with(transport, Some("s3cret")).await
    }

    /// A client that sends `token` as is, without trying it first.
    async fn client_with(
        &self,
        transport: TransportPreference,
        token: Option<&str>,
    ) -> SpacesdClient {
        let mut options = ConnectOptions::parse(&self.url)
            .unwrap()
            .transport(transport)
            .probe(false);
        if let Some(token) = token {
            options = options.token(token);
        }
        SpacesdClient::connect(options).await.unwrap()
    }

    fn put(&self, run: &str, file: &str, body: &str) {
        let dir = self.home.path().join(".cua/agents").join(run);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), body).unwrap();
    }

    /// What the host's reader makes of the log this server wrote.
    fn log(&self) -> Vec<access::AccessRecord> {
        let report = access::read(&self.ctx.config().access_log_path(), 1000);
        assert_eq!(report.error, None);
        report.recent
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[tokio::test]
async fn polling_the_runs_is_background_and_a_command_is_a_connection() {
    let f = Fixture::start().await;
    f.put("run-0000000a", "meta.json", "{\"n\":1}");
    f.put("run-0000000a", "state.json", "{\"status\":\"idle\"}");
    f.put("run-0000000b", "meta.json", "{\"n\":2}");
    f.put("notes", "meta.json", "{}");

    for transport in [TransportPreference::Native, TransportPreference::GrpcWeb] {
        let runs = f
            .client(transport)
            .await
            .agent_run_records()
            .await
            .unwrap()
            .expect("served");
        assert_eq!(
            runs,
            [
                AgentRunRecord {
                    run_id: "run-0000000a".into(),
                    meta_json: b"{\"n\":1}".to_vec(),
                    state_json: b"{\"status\":\"idle\"}".to_vec(),
                    alive: false,
                },
                AgentRunRecord {
                    run_id: "run-0000000b".into(),
                    meta_json: b"{\"n\":2}".to_vec(),
                    state_json: vec![],
                    alive: false,
                },
            ]
        );
    }
    let log = f.log();
    assert!(log
        .iter()
        .any(|r| r.what == "AgentRunsService/ListAgentRuns (background)"));
    assert!(
        log.iter().all(|r| r.kind() == AccessKind::Background),
        "{log:?}"
    );
    assert!(
        access::active(&log, now_ms()).is_empty(),
        "nobody connected"
    );
    // Nothing was started to answer, not even a process that ended.
    let c = f.client(TransportPreference::Native).await;
    assert!(c.list_processes(true).await.unwrap().is_empty());

    // The run's own process, by its tag, makes it alive; its helpers do not.
    let run = c
        .spawn(Command::shell("sleep 60").tag("cua-agent/run-0000000b"))
        .await
        .unwrap();
    let view = c
        .spawn(Command::shell("sleep 60").tag("cua-agent/run-0000000a/view"))
        .await
        .unwrap();
    let runs = c.agent_run_records().await.unwrap().unwrap();
    assert_eq!(
        runs.iter().map(|r| r.alive).collect::<Vec<_>>(),
        [false, true]
    );
    run.kill().await.unwrap();
    view.kill().await.unwrap();

    // Starting a process is still someone connected.
    let log = f.log();
    assert!(log
        .iter()
        .any(|r| r.what == "ProcessService" && r.kind() == AccessKind::Connection));
    assert_eq!(access::active(&log, now_ms()).len(), 1);
}

/// The records hold prompts: only the machine's own token reads them, not a
/// ticket that shows its desktop.
#[tokio::test]
async fn the_runs_are_refused_without_the_token() {
    let f = Fixture::start().await;
    f.put("run-0000000a", "meta.json", "{}");
    for transport in [TransportPreference::Native, TransportPreference::GrpcWeb] {
        let owner = f.client(transport).await;
        assert_eq!(owner.agent_run_records().await.unwrap().unwrap().len(), 1);
        for token in [None, Some(""), Some("wrong"), Some("s3cret2")] {
            let error = f
                .client_with(transport, token)
                .await
                .agent_run_records()
                .await
                .unwrap_err();
            assert!(
                matches!(error, Error::Unauthenticated(_)),
                "{transport:?} {token:?}: {error:?}"
            );
        }
        let ticket = owner
            .system()
            .create_viewer_ticket(CreateViewerTicketRequest::default())
            .await
            .unwrap()
            .into_inner()
            .ticket;
        let error = f
            .client_with(transport, Some(&ticket))
            .await
            .agent_run_records()
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::PermissionDenied(_)),
            "{transport:?}: {error:?}"
        );
    }
}

#[tokio::test]
async fn a_page_token_cannot_name_a_path() {
    let f = Fixture::start().await;
    let c = f.client(TransportPreference::Native).await;
    for after_run_id in ["../run-1", "run-../..", "run-a/b", "/etc"] {
        let error = c
            .agent_runs()
            .list_agent_runs(ListAgentRunsRequest {
                after_run_id: after_run_id.into(),
            })
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::InvalidArgument, "{after_run_id}");
    }
}

/// Records of a user this server cannot read as are left to the shell
/// listing, which can switch users.
#[tokio::test]
async fn records_of_another_user_are_left_to_the_client() {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let f = Fixture::start().await;
    f.ctx
        .update_init(|init| init.default_user = Some("root".into()));
    let c = f.client(TransportPreference::Native).await;
    assert_eq!(c.agent_run_records().await.unwrap(), None);
}

#[test]
fn only_the_listing_is_background() {
    use cua_spacesd_server::auth::{call_what, BACKGROUND_GRPC_METHODS};
    let kind = |path: &str| access::classify("ada", &call_what(path));
    assert_eq!(
        kind("/cua.env.v1.AgentRunsService/ListAgentRuns"),
        AccessKind::Background
    );
    assert_eq!(
        kind("/cua.env.v1.ProcessService/StartProcess"),
        AccessKind::Connection
    );
    assert_eq!(
        kind("/cua.env.v1.ProcessService/ListProcesses"),
        AccessKind::Connection
    );
    assert!(!BACKGROUND_GRPC_METHODS
        .iter()
        .any(|m| m.contains("ProcessService")));
}
