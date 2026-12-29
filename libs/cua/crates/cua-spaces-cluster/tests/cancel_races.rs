// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A cancel that arrives while the coordinator is starting what it cancels:
//! the job or gang ends canceled and does not run to its end. The moments
//! are held open by a journal that waits at a chosen write, or by a link
//! that delivers a cancel before the job.

mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use common::FakeExec;
use common::hosts::{config, wait_for};
use cua_cluster::JobSpec;
use cua_cluster::link::{LinkError, LocalLink, NodeLink};
use cua_cluster::node::{NodeConfig, NodeJobs};
use cua_proto::env::v1 as pb;
use cua_spaces_cluster::coordinator::gang::{self, GangSpec};
use cua_spaces_cluster::coordinator::journal::{Journal, JournalError, LogEntry};
use cua_spaces_cluster::coordinator::store::{self, NewJob, NodeRow};
use cua_spaces_cluster::coordinator::{Coordinator, LinkFactory};
use tokio::sync::Semaphore;

/// A pool log that stops at the first write of `kind` until it is let go.
struct Held {
    kind: &'static str,
    /// A permit once the write is there.
    reached: Semaphore,
    /// A permit once it may go on.
    go: Semaphore,
    head: AtomicU64,
    held: AtomicU64,
}

impl Held {
    fn at(kind: &'static str) -> Arc<Self> {
        Arc::new(Self {
            kind,
            reached: Semaphore::new(0),
            go: Semaphore::new(0),
            head: AtomicU64::new(0),
            held: AtomicU64::new(0),
        })
    }

    async fn reached(&self) {
        let p = tokio::time::timeout(Duration::from_secs(20), self.reached.acquire()).await;
        p.expect("the write never came").unwrap().forget();
    }
}

/// The journal a coordinator owns, over the [`Held`] the test keeps.
struct Log(Arc<Held>);

#[async_trait]
impl Journal for Log {
    fn replicated(&self) -> bool {
        true
    }

    async fn append(&self, from: u64, entries: Vec<LogEntry>) -> Result<u64, JournalError> {
        let h = &self.0;
        if entries.iter().any(|e| e.kind == h.kind) && h.held.fetch_add(1, Ordering::SeqCst) == 0 {
            h.reached.add_permits(1);
            h.go.acquire().await.unwrap().forget();
        }
        let head = from + entries.len() as u64;
        h.head.store(head, Ordering::SeqCst);
        Ok(head)
    }

    async fn snapshot(&self, _seq: u64, _data: Vec<u8>) -> Result<(), JournalError> {
        Ok(())
    }
}

fn runner(dir: &std::path::Path, exec: FakeExec) -> Arc<NodeJobs> {
    NodeJobs::open(
        NodeConfig {
            dir: dir.to_path_buf(),
            millicpus_total: 8000,
            memory_total_mb: 1 << 16,
            jobs_max: 0,
            min_available_mb: 0,
            retention: Duration::from_secs(3600),
            output_retention: Duration::from_secs(3600),
            boot_id: "b".into(),
        },
        Arc::new(exec),
    )
    .unwrap()
}

/// A coordinator with one host reached over `link`.
async fn one_host(
    dir: &std::path::Path,
    link: Arc<dyn NodeLink>,
    journal: Arc<dyn Journal>,
) -> Arc<Coordinator> {
    let links: LinkFactory = Arc::new(move |_: &NodeRow| Some(link.clone()));
    let c = Coordinator::start_with(config(&dir.join("coord")), Some(links), journal)
        .await
        .unwrap();
    c.add_node(NodeRow {
        name: "h".into(),
        direct: "test".into(),
        via: "direct".into(),
        state: "ready".into(),
        os: "linux".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    c
}

fn spec(argv: &[&str]) -> JobSpec {
    JobSpec {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        millicpus: 1000,
        memory_mb: 256,
        timeout_secs: 60,
        max_output_bytes: 1024,
        ..Default::default()
    }
}

fn job(key: &str, argv: &[&str], max_attempts: u32) -> NewJob {
    NewJob {
        key: key.into(),
        spec: spec(argv),
        max_attempts,
    }
}

async fn ended(c: &Coordinator, id: i64) -> store::JobRow {
    wait_for("the job to end", Duration::from_secs(20), async || {
        let j = c.store().call(move |c| store::job(c, id)).await.unwrap()?;
        store::state::is_terminal(&j.state).then_some(j)
    })
    .await
}

/// Canceled after the scheduler chose a host and before that is recorded:
/// the job is never sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_canceled_while_it_is_being_dispatched_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let local = Arc::new(LocalLink::new(
        runner(&dir.path().join("h"), exec.clone()),
        "h",
        "linux",
    ));
    // The round that places a job first records the ones out of attempts.
    let held = Held::at("end_queued");
    let c = one_host(dir.path(), local, Arc::new(Log(held.clone()))).await;
    let ids = c
        .submit(
            "r",
            0,
            vec![
                job("spent", &["true"], 0),
                job("wanted", &["sleep", "50"], 3),
            ],
        )
        .await
        .unwrap();
    let id = ids[1].0;
    held.reached().await;
    let cancel = tokio::spawn({
        let c = c.clone();
        async move { c.cancel_job(id).await }
    });
    // Its write waits behind the one held.
    tokio::time::sleep(Duration::from_millis(300)).await;
    held.go.add_permits(1);
    let said = cancel.await.unwrap().unwrap();
    assert_eq!(said, "canceling");
    let j = ended(&c, id).await;
    assert_eq!(j.state, store::state::CANCELED, "{}", j.error);
    assert!(exec.seen.lock().unwrap().starts.is_empty(), "it ran");
    // The capacity it was placed with is free again: another job runs.
    let next = c
        .submit("r2", 0, vec![job("next", &["true"], 1)])
        .await
        .unwrap();
    assert_eq!(ended(&c, next[0].0).await.state, store::state::SUCCEEDED);
    c.stop();
}

/// A host whose first job arrives after its cancel (they are separate calls),
/// and whose feed says so later than the answer to the job.
struct CancelFirst {
    host: LocalLink,
    answered: Semaphore,
    canceled: Semaphore,
    sent: Semaphore,
}

#[async_trait]
impl NodeLink for CancelFirst {
    async fn run(&self, req: pb::RunHostJobsRequest) -> Result<pb::RunHostJobsResponse, LinkError> {
        self.sent.add_permits(1);
        // Kept: only the first run waits.
        let _canceled = self.canceled.acquire().await.unwrap();
        let r = self.host.run(req).await;
        self.answered.add_permits(1);
        r
    }
    async fn get(&self, job_id: &str) -> Result<pb::GetHostJobResponse, LinkError> {
        self.host.get(job_id).await
    }
    async fn list(
        &self,
        req: pb::ListHostJobsRequest,
    ) -> Result<pb::ListHostJobsResponse, LinkError> {
        let r = self.host.list(req).await?;
        if !r.jobs.is_empty() {
            let _answered = self.answered.acquire().await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(r)
    }
    async fn cancel(
        &self,
        req: pb::CancelHostJobRequest,
    ) -> Result<pb::CancelHostJobResponse, LinkError> {
        let r = self.host.cancel(req).await;
        self.canceled.add_permits(1);
        r
    }
    async fn host(&self) -> Result<pb::GetHostSpacesResponse, LinkError> {
        self.host.host().await
    }
    async fn create_space(
        &self,
        req: pb::CreateHostSpaceRequest,
    ) -> Result<pb::HostSpace, LinkError> {
        self.host.create_space(req).await
    }
    async fn delete_space(&self, space: &str) -> Result<String, LinkError> {
        self.host.delete_space(space).await
    }
    fn describe(&self) -> String {
        "cancel first".into()
    }
}

/// The cancel overtakes the job on the way to its host, which then refuses
/// the job: it ends canceled, it is not queued again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_that_overtakes_its_job_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let link = Arc::new(CancelFirst {
        host: LocalLink::new(runner(&dir.path().join("h"), exec.clone()), "h", "linux"),
        answered: Semaphore::new(0),
        canceled: Semaphore::new(0),
        sent: Semaphore::new(0),
    });
    let c = one_host(dir.path(), link.clone(), Arc::new(Log(Held::at("never")))).await;
    let id = c
        .submit("r", 0, vec![job("k", &["sleep", "50"], 3)])
        .await
        .unwrap()[0]
        .0;
    link.sent.acquire().await.unwrap().forget();
    c.cancel_job(id).await.unwrap();
    let j = ended(&c, id).await;
    assert_eq!(j.state, store::state::CANCELED, "{}", j.error);
    assert!(exec.seen.lock().unwrap().starts.is_empty(), "it ran");
    c.stop();
}

/// Canceled while its placement is being recorded: the gang ends canceled and
/// its members are stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gang_canceled_while_it_is_being_placed_ends_canceled() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let local = Arc::new(LocalLink::new(
        runner(&dir.path().join("h"), exec.clone()),
        "h",
        "linux",
    ));
    let held = Held::at("gang_place");
    let c = one_host(dir.path(), local, Arc::new(Log(held.clone()))).await;
    c.submit_gang(
        "g",
        GangSpec {
            min: 1,
            max: 1,
            retries: 0,
            spec: spec(&["hang"]),
            policy: Default::default(),
        },
    )
    .await
    .unwrap();
    held.reached().await;
    let cancel = tokio::spawn({
        let c = c.clone();
        async move { c.cancel_run("g").await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    held.go.add_permits(1);
    cancel.await.unwrap().unwrap();
    let row = wait_for("the gang to end", Duration::from_secs(20), async || {
        let g = c.store().call(|c| gang::gang(c, "g")).await.unwrap()?;
        (g.finished_ms > 0).then_some(g)
    })
    .await;
    assert_eq!(row.state, gang::gstate::CANCELED, "{}", row.error);
    let live: HashSet<String> = exec.seen.lock().unwrap().live.clone();
    assert!(live.is_empty(), "still running: {live:?}");
    c.stop();
}
