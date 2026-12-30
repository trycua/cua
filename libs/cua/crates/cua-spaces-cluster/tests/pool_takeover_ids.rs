// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A machine that takes the pool over from the log numbers the jobs as the
//! machine before it did, whatever submits were repeated meanwhile.

use std::path::Path;
use std::sync::Arc;

use cua_cluster::JobSpec;
use cua_spaces_cluster::coordinator::store::{self, NewJob};
use cua_spaces_cluster::coordinator::{Config, Coordinator, journal};
use cua_spaces_cluster::pool::memlog::MemPool;

fn jobs(run: &str, n: usize) -> Vec<NewJob> {
    (0..n)
        .map(|i| NewJob {
            key: format!("{run}/{i}"),
            spec: JobSpec {
                argv: vec!["true".into()],
                ..Default::default()
            },
            max_attempts: 1,
        })
        .collect()
}

/// Takes the lease as `who` and coordinates from the log.
async fn take_over(pool: &MemPool, who: &str, dir: &Path) -> Result<Arc<Coordinator>, String> {
    pool.expire();
    let log = pool.log(pool.acquire(who).expect("the lease"));
    let dir = dir.join(who);
    std::fs::create_dir_all(&dir).unwrap();
    journal::rebuild(&dir.join("cluster.db"), "pool", &log).await?;
    Coordinator::start_with(Config::new(&dir), None, Arc::new(log))
        .await
        .map_err(|e| e.to_string())
}

async fn numbered(c: &Coordinator) -> Vec<(i64, String, String)> {
    c.store()
        .call(|c| store::jobs(c, "", "", 0, 100, false))
        .await
        .unwrap()
        .into_iter()
        .map(|j| (j.id, j.key, j.state))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_submit_does_not_shift_the_job_ids_of_the_next_holder() {
    let dir = tempfile::tempdir().unwrap();
    let pool = MemPool::new();
    let first = take_over(&pool, "a", dir.path()).await.unwrap();
    let made = first.submit("r1", 0, jobs("r1", 3)).await.unwrap();
    // The client did not hear the answer and asks again.
    for _ in 0..2 {
        let again = first.submit("r1", 0, jobs("r1", 3)).await.unwrap();
        assert!(again.iter().all(|(_, existed)| *existed));
        assert!(again.iter().map(|j| j.0).eq(made.iter().map(|j| j.0)));
    }
    // Some of it new: only that is added.
    let more = first.submit("r1", 0, jobs("r1", 4)).await.unwrap();
    assert_eq!(more.iter().filter(|(_, existed)| !existed).count(), 1);
    let next = first.submit("r2", 0, jobs("r2", 2)).await.unwrap();
    assert_eq!(first.cancel_job(next[0].0).await.unwrap(), "canceled");
    let before = numbered(&first).await;
    first.stop();

    let second = take_over(&pool, "b", dir.path())
        .await
        .expect("another machine takes over from the log");
    assert_eq!(numbered(&second).await, before);
    second.stop();
}
