// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The coordinator with hosts that are slow, answer half of what was asked, or
//! stop answering: one of them holds up only its own work, and no Space is
//! left behind that nobody knows of.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use common::FakeExec;
use common::hosts::{config, wait_for};
use cua_cluster::JobSpec;
use cua_cluster::link::{LinkError, LocalLink, NodeLink};
use cua_cluster::node::{NodeConfig, NodeJobs};
use cua_proto::env::v1 as pb;
use cua_spaces_cluster::coordinator::durable::{DurableSpec, state as dstate};
use cua_spaces_cluster::coordinator::sessions::SessionSpec;
use cua_spaces_cluster::coordinator::store::{NewJob, NodeRow};
use cua_spaces_cluster::coordinator::{Coordinator, SpaceRequest};

/// What a [`SlowHost`] does wrong, and what it was asked.
#[derive(Default)]
struct Knobs {
    /// It answers no call.
    down: AtomicBool,
    /// How long a cancel takes (ms), and whether its answer is lost.
    cancel_ms: AtomicU64,
    cancel_lost: AtomicBool,
    cancels: AtomicUsize,
    /// How long creating a Space named `slow...` takes (ms).
    create_ms: AtomicU64,
    /// Creates started.
    creates: AtomicUsize,
    /// Created Spaces have no address.
    no_address: AtomicBool,
    spaces: Mutex<Vec<pb::HostSpace>>,
}

/// A real job runner in this process behind [`Knobs`], and Spaces that are
/// names.
struct SlowHost {
    jobs: LocalLink,
    knobs: Arc<Knobs>,
}

impl SlowHost {
    fn reach(&self) -> Result<(), LinkError> {
        if self.knobs.down.load(Ordering::SeqCst) {
            return Err(LinkError::Unreachable("down".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl NodeLink for SlowHost {
    async fn run(&self, req: pb::RunHostJobsRequest) -> Result<pb::RunHostJobsResponse, LinkError> {
        self.reach()?;
        self.jobs.run(req).await
    }
    async fn get(&self, job_id: &str) -> Result<pb::GetHostJobResponse, LinkError> {
        self.reach()?;
        self.jobs.get(job_id).await
    }
    async fn list(
        &self,
        req: pb::ListHostJobsRequest,
    ) -> Result<pb::ListHostJobsResponse, LinkError> {
        self.reach()?;
        self.jobs.list(req).await
    }
    async fn cancel(
        &self,
        req: pb::CancelHostJobRequest,
    ) -> Result<pb::CancelHostJobResponse, LinkError> {
        self.reach()?;
        let ms = self.knobs.cancel_ms.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(ms)).await;
        self.knobs.cancels.fetch_add(1, Ordering::SeqCst);
        if self.knobs.cancel_lost.load(Ordering::SeqCst) {
            return Err(LinkError::Unreachable("no answer".into()));
        }
        self.jobs.cancel(req).await
    }
    async fn host(&self) -> Result<pb::GetHostSpacesResponse, LinkError> {
        self.reach()?;
        let mut h = self.jobs.host().await?;
        h.spaces = self.knobs.spaces.lock().unwrap().clone();
        Ok(h)
    }
    async fn create_space(
        &self,
        req: pb::CreateHostSpaceRequest,
    ) -> Result<pb::HostSpace, LinkError> {
        self.reach()?;
        self.knobs.creates.fetch_add(1, Ordering::SeqCst);
        if req.name.starts_with("slow") {
            let ms = self.knobs.create_ms.load(Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        let space = pb::HostSpace {
            local_space: format!("local:{}", req.name),
            name: req.name,
            kind: "container".into(),
            direct_port: if self.knobs.no_address.load(Ordering::SeqCst) {
                0
            } else {
                40000
            },
            direct_token: "t".into(),
            ..Default::default()
        };
        self.knobs.spaces.lock().unwrap().push(space.clone());
        Ok(space)
    }
    async fn delete_space(&self, space: &str) -> Result<String, LinkError> {
        self.reach()?;
        let mut all = self.knobs.spaces.lock().unwrap();
        let before = all.len();
        all.retain(|s| s.local_space != space);
        if all.len() == before {
            return Err(LinkError::NotFound(space.into()));
        }
        Ok(space.into())
    }
    fn describe(&self) -> String {
        "slow".into()
    }
}

/// A coordinator with one [`SlowHost`], `h`.
async fn lab(dir: &std::path::Path) -> (Arc<Coordinator>, Arc<Knobs>) {
    let jobs = NodeJobs::open(
        NodeConfig {
            dir: dir.join("h"),
            millicpus_total: 64_000,
            memory_total_mb: 1 << 20,
            jobs_max: 0,
            min_available_mb: 0,
            retention: Duration::from_secs(3600),
            output_retention: Duration::from_secs(3600),
            boot_id: "b".into(),
        },
        Arc::new(FakeExec::new()),
    )
    .unwrap();
    let knobs = Arc::new(Knobs::default());
    let link: Arc<dyn NodeLink> = Arc::new(SlowHost {
        jobs: LocalLink::new(jobs, "h", "linux"),
        knobs: knobs.clone(),
    });
    let mut cfg = config(&dir.join("c"));
    cfg.session_tick = Duration::from_millis(100);
    let coord = Coordinator::start(cfg, Some(Arc::new(move |_: &NodeRow| Some(link.clone()))))
        .await
        .unwrap();
    coord
        .add_node(NodeRow {
            name: "h".into(),
            direct: "127.0.0.1:9".into(),
            via: "direct".into(),
            state: "ready".into(),
            os: "linux".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    ready(&coord).await;
    (coord, knobs)
}

async fn ready(coord: &Coordinator) {
    wait_for("the host is up", Duration::from_secs(20), async || {
        coord
            .nodes()
            .iter()
            .any(|n| n.health == "ready")
            .then_some(())
    })
    .await;
}

const JOBS: usize = 16;

/// [`JOBS`] jobs that hang, all running on `h`.
async fn hanging(coord: &Coordinator) {
    let jobs = (0..JOBS)
        .map(|i| NewJob {
            key: format!("k{i}"),
            spec: JobSpec {
                argv: vec!["hang".into()],
                millicpus: 1000,
                memory_mb: 256,
                timeout_secs: 600,
                ..Default::default()
            },
            max_attempts: 5,
        })
        .collect();
    coord.submit("r", 0, jobs).await.unwrap();
    running(coord).await;
}

async fn running(coord: &Coordinator) {
    wait_for("every job runs", Duration::from_secs(30), async || {
        coord
            .nodes()
            .iter()
            .any(|n| n.jobs_running as usize == JOBS)
            .then_some(())
    })
    .await;
}

/// Removing a host that no longer answers takes one time limit, not one per
/// job it ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_does_not_answer_is_removed_without_waiting_for_each_job() {
    let dir = tempfile::tempdir().unwrap();
    let (coord, knobs) = lab(dir.path()).await;
    hanging(&coord).await;
    knobs.cancel_ms.store(1000, Ordering::SeqCst);
    knobs.cancel_lost.store(true, Ordering::SeqCst);
    let at = Instant::now();
    coord.remove_node("h").await.unwrap();
    assert!(at.elapsed() < Duration::from_secs(8), "{:?}", at.elapsed());
    assert!(coord.node_rows().is_empty());
    coord.stop();
}

/// The attempts given up on a host that was gone are cancelled together when
/// it is back: its lease waits for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_is_back_is_told_of_every_lost_attempt_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (coord, knobs) = lab(dir.path()).await;
    hanging(&coord).await;
    knobs.down.store(true, Ordering::SeqCst);
    wait_for("the host is down", Duration::from_secs(20), async || {
        coord
            .nodes()
            .iter()
            .any(|n| n.health == "down")
            .then_some(())
    })
    .await;
    knobs.cancel_ms.store(1000, Ordering::SeqCst);
    let at = Instant::now();
    knobs.down.store(false, Ordering::SeqCst);
    wait_for("every cancel", Duration::from_secs(60), async || {
        (knobs.cancels.load(Ordering::SeqCst) >= JOBS).then_some(())
    })
    .await;
    assert!(at.elapsed() < Duration::from_secs(8), "{:?}", at.elapsed());
    coord.stop();
}

/// A Space a host made without an address is deleted, not left running where
/// nobody knows of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_without_an_address_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (coord, knobs) = lab(dir.path()).await;
    knobs.no_address.store(true, Ordering::SeqCst);
    let e = coord
        .place_space(SpaceRequest {
            name: "s".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(e.to_string().contains("created no direct port"), "{e}");
    assert_eq!(knobs.creates.load(Ordering::SeqCst), 1);
    assert!(knobs.spaces.lock().unwrap().is_empty());
    coord.stop();
}

/// The coordinator stops while a durable Space is created: the copy it can no
/// longer record is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_durable_copy_that_is_not_recorded_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (coord, knobs) = lab(dir.path()).await;
    knobs.create_ms.store(1500, Ordering::SeqCst);
    let c = coord.clone();
    let create =
        tokio::spawn(async move { c.durable_create("slow", DurableSpec::default()).await });
    wait_for("the create started", Duration::from_secs(10), async || {
        (knobs.creates.load(Ordering::SeqCst) == 1).then_some(())
    })
    .await;
    coord.stop();
    create.await.unwrap().unwrap_err();
    assert!(knobs.spaces.lock().unwrap().is_empty());
}

/// A durable Space deleted while its host is down and created again under its
/// name: the old copy is still deleted once the host answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_created_again_still_deletes_the_copy_on_a_host_that_was_down() {
    let dir = tempfile::tempdir().unwrap();
    let (coord, knobs) = lab(dir.path()).await;
    coord
        .durable_create("work", DurableSpec::default())
        .await
        .unwrap();
    let old = knobs.spaces.lock().unwrap()[0].local_space.clone();
    knobs.down.store(true, Ordering::SeqCst);
    wait_for("the host is down", Duration::from_secs(20), async || {
        coord
            .nodes()
            .iter()
            .any(|n| n.health == "down")
            .then_some(())
    })
    .await;
    coord.durable_delete("work").await.unwrap();
    coord
        .durable_create_later("work", DurableSpec::default())
        .await
        .unwrap();
    knobs.down.store(false, Ordering::SeqCst);
    wait_for("the new copy", Duration::from_secs(30), async || {
        let d = coord.durable_get("work").await.ok()?;
        (d.state == dstate::RUNNING).then_some(())
    })
    .await;
    wait_for(
        "the old copy is gone",
        Duration::from_secs(10),
        async || {
            let all = knobs.spaces.lock().unwrap();
            (all.len() == 1 && all[0].local_space != old).then_some(())
        },
    )
    .await;
    coord.stop();
}

/// The fencing token goes on across a delete: a holder of the deleted Space
/// never passes for the holder of the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lease_of_a_deleted_space_never_counts_for_the_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let (coord, _knobs) = lab(dir.path()).await;
    let ttl = Duration::from_secs(60);
    coord
        .durable_create("work", DurableSpec::default())
        .await
        .unwrap();
    let old = coord.durable_acquire("work", "ada", ttl).await.unwrap();
    coord.durable_delete("work").await.unwrap();
    assert!(coord.durable_get("work").await.is_err());
    coord
        .durable_create("work", DurableSpec::default())
        .await
        .unwrap();
    let new = coord.durable_acquire("work", "bob", ttl).await.unwrap();
    assert!(new.lease_token > old.lease_token, "{}", new.lease_token);
    assert!(
        coord
            .durable_connection("work", old.lease_token)
            .await
            .is_err()
    );
    assert!(
        coord
            .durable_release("work", old.lease_token)
            .await
            .is_err()
    );
    coord
        .durable_renew("work", new.lease_token, ttl)
        .await
        .unwrap();
    coord.stop();
}

/// A create that takes long holds up neither the other durable Spaces nor the
/// sessions that do not use it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_create_holds_up_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let (coord, knobs) = lab(dir.path()).await;
    knobs.create_ms.store(20_000, Ordering::SeqCst);
    let driver = |script: &str, space: &str| SessionSpec {
        argv: vec!["driver".into(), script.into()],
        space: space.into(),
        ..Default::default()
    };
    coord
        .session_start("work", driver("1=crashafter:1000;2=hang", ""), 0)
        .await
        .unwrap();
    // The loops look at them in the order of their names.
    coord
        .durable_create_later("slow", DurableSpec::default())
        .await
        .unwrap();
    wait_for(
        "the slow create started",
        Duration::from_secs(10),
        async || (knobs.creates.load(Ordering::SeqCst) == 1).then_some(()),
    )
    .await;
    let at = Instant::now();
    coord
        .durable_create_later("zoom", DurableSpec::default())
        .await
        .unwrap();
    // It waits for its Space, whose create holds the Space's lock.
    let c = coord.clone();
    let blocked = driver("1=hang", "slow");
    tokio::spawn(async move { c.session_start("blocked", blocked, 0).await });
    wait_for(
        "the other Space runs",
        Duration::from_secs(12),
        async || {
            let d = coord.durable_get("zoom").await.ok()?;
            (d.state == dstate::RUNNING).then_some(())
        },
    )
    .await;
    wait_for(
        "the other session is driven again",
        Duration::from_secs(12),
        async || {
            let s = coord.session_get("work").await.ok()?;
            (s.epoch == 2).then_some(())
        },
    )
    .await;
    assert!(at.elapsed() < Duration::from_secs(18), "{:?}", at.elapsed());
    assert_eq!(
        coord.durable_get("slow").await.unwrap().state,
        dstate::PENDING
    );
    coord.stop();
}
