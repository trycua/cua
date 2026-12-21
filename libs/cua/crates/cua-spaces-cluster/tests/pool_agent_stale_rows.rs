// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A store left by cua 0.9.0 holds duplicate direct rows for one host (#6204).
//! The first start over it must not dial them: the first discovery removes
//! them (#8811).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use common::FakeExec;
use cua_cluster::link::{LocalLink, NodeLink};
use cua_cluster::node::{NodeConfig, NodeJobs};
use cua_spaces_cluster::coordinator::store::NodeRow;
use cua_spaces_cluster::coordinator::{Config, Coordinator, LinkFactory};
use cua_spaces_cluster::pool::relay::RelayPool;
use cua_spaces_cluster::pool::{AgentConfig, Host, PoolAgent, PoolMachine};

struct OneHost {
    other: Arc<NodeJobs>,
    addr: String,
}

#[async_trait]
impl Host for OneHost {
    async fn relay(&self) -> Option<RelayPool> {
        None
    }
    fn name(&self) -> String {
        "laptop".into()
    }
    fn machine_id(&self) -> String {
        String::new()
    }
    fn provides_spaces(&self) -> bool {
        false
    }
    async fn account_machines(&self) -> Result<Vec<PoolMachine>, String> {
        Ok(vec![])
    }
    async fn direct_machines(&self) -> Vec<PoolMachine> {
        // Discovery that is slow to answer (it asks each host for its OS).
        tokio::time::sleep(Duration::from_secs(1)).await;
        vec![PoolMachine {
            row: NodeRow {
                name: "studio".into(),
                direct: self.addr.clone(),
                via: "direct".into(),
                os: "linux".into(),
                ..Default::default()
            },
            link: Arc::new(LocalLink::new(self.other.clone(), "studio", "linux").owned_by("local")),
        }]
    }
    async fn local_runner(&self) -> Option<Arc<dyn NodeLink>> {
        None
    }
    fn elastic(&self) -> Option<(NodeRow, LinkFactory)> {
        None
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_of_stale_direct_rows_is_not_dialed_before_the_first_discovery() {
    let dir = tempfile::tempdir().unwrap();
    // A listener that counts connections and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counted = accepted.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            held.push(sock);
        }
    });
    // The store as 0.9.0 left it: `studio`, and copies of it draining.
    let own = dir.path().join("pool").join("own");
    let store = Coordinator::start(Config::new(&own), None).await.unwrap();
    let row = |name: &str, state: &str| NodeRow {
        name: name.into(),
        direct: addr.clone(),
        via: "direct".into(),
        os: "linux".into(),
        state: state.into(),
        ..Default::default()
    };
    store.add_node(row("studio", "ready")).await.unwrap();
    for n in 2..=21 {
        store
            .add_node(row(&format!("studio-{n}"), "draining"))
            .await
            .unwrap();
    }
    store.stop();
    drop(store);
    tokio::time::sleep(Duration::from_millis(300)).await;
    accepted.store(0, Ordering::SeqCst);

    let other = NodeJobs::open(
        NodeConfig {
            dir: dir.path().join("other"),
            millicpus_total: 8000,
            memory_total_mb: 1 << 16,
            jobs_max: 0,
            min_available_mb: 0,
            retention: Duration::from_secs(3600),
            output_retention: Duration::from_secs(3600),
            boot_id: "b".into(),
        },
        Arc::new(FakeExec::new()),
    )
    .unwrap();
    let agent = PoolAgent::start(
        dir.path().join("pool"),
        Arc::new(OneHost {
            other,
            addr: addr.clone(),
        }),
        AgentConfig {
            lease_ttl: Duration::from_secs(3),
            discover_every: Duration::from_millis(200),
            coordinator: |d| {
                let mut c = Config::new(d);
                c.poll_wait = Duration::from_millis(200);
                c
            },
            keys_grace: Duration::from_secs(2),
            space_setup: None,
        },
    )
    .await
    .unwrap();
    let names: Vec<String> = agent.own().nodes().into_iter().map(|n| n.name).collect();
    assert_eq!(names, ["studio"], "the duplicates were not removed");
    // One host, one connection: the 20 stale rows were never dialed.
    assert!(
        accepted.load(Ordering::SeqCst) <= 2,
        "{} connections to one host",
        accepted.load(Ordering::SeqCst)
    );
    agent.shutdown().await;
}
