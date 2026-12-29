//! The host's job runner: idempotent re-delivery, attempt fencing,
//! accept/reject from its own capacity, the change feed, and recovery
//! after the runner restarts mid-job.

mod common;

use std::future::Future as _;
use std::sync::Arc;
use std::time::Duration;

use common::{FakeExec, spec};
use cua_cluster::node::{FENCED, NodeConfig, NodeJobs, SharedRoom, SharedUse, lease_ref};
use cua_proto::env::v1::{HostJobRef, ListHostJobsRequest};

fn config(dir: &std::path::Path, cpus: u32) -> NodeConfig {
    NodeConfig {
        dir: dir.to_path_buf(),
        millicpus_total: cpus * 1000,
        memory_total_mb: 64 * 1024,
        jobs_max: 0,
        min_available_mb: 0,
        retention: Duration::from_secs(3600),
        output_retention: Duration::from_secs(3600),
        boot_id: "boot".into(),
    }
}

async fn wait_state(jobs: &NodeJobs, id: &str, state: &str) -> cua_cluster::ledger::JobRecord {
    for _ in 0..500 {
        if let Some(r) = jobs.get(id)
            && r.state().as_str() == state
        {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{id} never became {state}: {:?}", jobs.get(id));
}

/// Delivering the same job and attempt again returns its record; it runs
/// once.
#[tokio::test]
async fn a_redelivered_job_runs_once() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(exec.clone())).unwrap();
    let a = jobs
        .run_batch(vec![spec("j1", 1, &["echo", "hi"])], "s")
        .await;
    assert_eq!(a[0].outcome, "accepted");
    let done = wait_state(&jobs, "j1", "succeeded").await;
    assert_eq!(done.stdout, b"hi\n");
    let again = jobs
        .run_batch(vec![spec("j1", 1, &["echo", "hi"])], "s")
        .await;
    assert_eq!(again[0].outcome, "duplicate");
    let rec = again[0].job.as_ref().unwrap();
    assert_eq!(
        (rec.state.as_str(), rec.stdout.as_slice()),
        ("succeeded", &b"hi\n"[..])
    );
    assert_eq!(exec.starts("j1"), 1);
}

/// A lower attempt is stale; a higher one cancels the running one and runs.
#[tokio::test]
async fn attempts_fence_older_deliveries() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(exec.clone())).unwrap();
    assert_eq!(
        jobs.run_batch(vec![spec("j", 2, &["hang"])], "s").await[0].outcome,
        "accepted"
    );
    let stale = jobs.run_batch(vec![spec("j", 1, &["hang"])], "s").await;
    assert_eq!(stale[0].outcome, "stale");
    assert!(stale[0].reason.contains("older"), "{}", stale[0].reason);
    assert_eq!(
        jobs.run_batch(vec![spec("j", 3, &["echo", "x"])], "s")
            .await[0]
            .outcome,
        "accepted"
    );
    let r = wait_state(&jobs, "j", "succeeded").await;
    assert_eq!(r.attempt, 3);
    // The superseded attempt was canceled and recorded nothing.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(jobs.get("j").unwrap().attempt, 3);
    assert_eq!(exec.seen.lock().unwrap().live.len(), 0);
    assert_eq!(jobs.status().jobs_running, 0);
}

/// A cancel of a job never seen records a fence: that attempt, arriving
/// late, is refused; the next one runs.
#[tokio::test]
async fn a_cancel_before_delivery_fences_the_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(exec.clone())).unwrap();
    let t = jobs.cancel("late", 1, "it ran elsewhere").await;
    assert_eq!(t.state().as_str(), "canceled");
    let late = jobs.run_batch(vec![spec("late", 1, &["echo"])], "s").await;
    assert_eq!(late[0].outcome, "stale");
    assert_eq!(exec.starts("late"), 0);
    assert_eq!(
        jobs.run_batch(vec![spec("late", 2, &["echo"])], "s").await[0].outcome,
        "accepted"
    );
    wait_state(&jobs, "late", "succeeded").await;
    // A cancel of a running job stops it.
    jobs.run_batch(vec![spec("run", 1, &["hang"])], "s").await;
    wait_state(&jobs, "run", "running").await;
    jobs.cancel("run", 0, "owner").await;
    let c = wait_state(&jobs, "run", "canceled").await;
    assert_eq!(c.error, "owner");
}

/// A peer can fail while this host is still recording its acceptance.
#[tokio::test]
async fn a_cancel_during_acceptance_stops_the_member_before_execution() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let jobs = NodeJobs::open(config(dir.path(), 1), Arc::new(exec.clone())).unwrap();
    let mut batch = std::pin::pin!(jobs.run_batch(vec![spec("peer", 1, &["hang"])], "s"));
    // Poll up to the ledger write, then deliver the cancel before letting
    // the batch resume (or its spawned task run if the write already won).
    let first = futures_util::poll!(batch.as_mut());
    assert_eq!(jobs.status().jobs_running, 1);
    jobs.cancel("peer", 1, "stopped with its gang").await;
    let acks = match first {
        std::task::Poll::Ready(acks) => acks,
        std::task::Poll::Pending => batch.await,
    };
    assert_eq!(acks[0].outcome, "accepted");
    let end = wait_state(&jobs, "peer", "canceled").await;
    assert_eq!(end.error, "stopped with its gang");
    assert_eq!(exec.starts("peer"), 0);
    assert_eq!(jobs.status().jobs_running, 0);
}

/// Both attempts are accepted before the batch's single ledger write.
#[tokio::test]
async fn a_newer_attempt_fences_an_earlier_one_in_the_same_batch() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let jobs = NodeJobs::open(config(dir.path(), 2), Arc::new(exec.clone())).unwrap();
    let acks = jobs
        .run_batch(
            vec![spec("j", 1, &["hang"]), spec("j", 2, &["echo", "ok"])],
            "s",
        )
        .await;
    assert_eq!(acks.len(), 2);
    for ack in &acks {
        assert_eq!(ack.outcome, "accepted");
        let record = ack.job.as_ref().unwrap();
        assert_eq!(record.attempt, ack.attempt);
        assert!(record.seq > 0);
    }
    let end = wait_state(&jobs, "j", "succeeded").await;
    assert_eq!(end.attempt, 2);
    assert_eq!(exec.starts("j"), 1);
    assert_eq!(jobs.status().jobs_running, 0);
}

/// A job that does not fit what is free is rejected, not queued.
#[tokio::test]
async fn jobs_beyond_capacity_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 2), Arc::new(FakeExec::new())).unwrap();
    let acks = jobs
        .run_batch(
            vec![
                spec("a", 1, &["hang"]),
                spec("b", 1, &["hang"]),
                spec("c", 1, &["hang"]),
            ],
            "s",
        )
        .await;
    let outcomes: Vec<&str> = acks.iter().map(|a| a.outcome.as_str()).collect();
    assert_eq!(outcomes, ["accepted", "accepted", "rejected"]);
    assert!(acks[2].reason.contains("CPU"), "{}", acks[2].reason);
    let st = jobs.status();
    assert_eq!((st.millicpus_free, st.jobs_running), (0, 2));
    let mut microvm = spec("m", 1, &["echo"]);
    microvm.kind = "microvm".into();
    let r = jobs.run_batch(vec![microvm], "s").await;
    assert!(
        r[0].reason.contains("does not create microvm"),
        "{}",
        r[0].reason
    );
    jobs.set_draining(true);
    jobs.cancel("a", 0, "").await;
    wait_state(&jobs, "a", "canceled").await;
    let r = jobs.run_batch(vec![spec("d", 1, &["echo"])], "s").await;
    assert!(r[0].reason.contains("draining"), "{}", r[0].reason);
}

/// Overcommit multiplies what jobs may reserve; the available-memory floor
/// still refuses work when the machine itself runs low.
#[tokio::test]
async fn overcommit_reserves_more_but_keeps_a_memory_floor() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path(), 2);
    cfg.apply_overcommit(1.0);
    assert_eq!((cfg.millicpus_total, cfg.min_available_mb), (2000, 0));
    cfg.apply_overcommit(2.0);
    assert_eq!(
        (cfg.millicpus_total, cfg.memory_total_mb),
        (4000, 128 * 1024)
    );
    assert!(cfg.min_available_mb >= 1024);
    let jobs = NodeJobs::open(cfg, Arc::new(FakeExec::new())).unwrap();
    let acks = jobs
        .run_batch(
            (0..5)
                .map(|i| spec(&format!("o{i}"), 1, &["hang"]))
                .collect(),
            "s",
        )
        .await;
    let accepted = acks.iter().filter(|a| a.outcome == "accepted").count();
    // Four 1-CPU jobs on two CPUs at 2x; the fifth does not fit.
    assert_eq!(accepted, 4, "{acks:?}");

    // A floor above what any machine has: everything is refused, saying why.
    let dir2 = tempfile::tempdir().unwrap();
    let mut low = config(dir2.path(), 2);
    low.min_available_mb = u64::MAX;
    let jobs = NodeJobs::open(low, Arc::new(FakeExec::new())).unwrap();
    let r = jobs.run_batch(vec![spec("x", 1, &["echo"])], "s").await;
    if cua_cluster::sysinfo::available_memory_mb().is_some() {
        assert_eq!(r[0].outcome, "rejected");
        assert!(r[0].reason.contains("low on memory"), "{}", r[0].reason);
    }
}

/// Jobs accepted moments ago count against available memory before their
/// Spaces have allocated it: a burst cannot overshoot the floor.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_burst_counts_memory_its_spaces_have_not_taken_yet() {
    let dir = tempfile::tempdir().unwrap();
    let phys = cua_cluster::sysinfo::total_memory_mb().unwrap();
    let avail = cua_cluster::sysinfo::available_memory_mb().unwrap();
    let mut cfg = config(dir.path(), 64);
    // Reservations overcommitted 2x: a 1024 MiB job is expected to use 512.
    cfg.memory_total_mb = phys * 2;
    cfg.min_available_mb = avail.saturating_sub(3 * 512 + 256);
    let jobs = NodeJobs::open(cfg, Arc::new(FakeExec::new())).unwrap();
    let specs = (0..5)
        .map(|i| {
            let mut s = spec(&format!("b{i}"), 1, &["hang"]);
            s.memory_mb = 1024;
            s
        })
        .collect();
    let acks = jobs.run_batch(specs, "s").await;
    let outcomes: Vec<&str> = acks.iter().map(|a| a.outcome.as_str()).collect();
    assert_eq!(&outcomes[..3], ["accepted"; 3], "{acks:?}");
    assert_eq!(outcomes[3], "rejected", "{acks:?}");
    assert!(
        acks[3].reason.contains("still starting"),
        "{}",
        acks[3].reason
    );
    // The host reports itself full for a 1 GiB job, so a scheduler stops
    // sending work it would refuse.
    let free = jobs.status().memory_free_mb;
    assert!(free < 1024, "{free}");
}

/// The feed returns what changed after a position, and a long poll wakes
/// on the next change.
#[tokio::test]
async fn the_feed_long_polls_for_changes() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    let first = jobs.list(0, 0, Duration::ZERO, true).await;
    assert!(first.jobs.is_empty());
    let pos = first.next_seq;
    let j2 = jobs.clone();
    let waiter = tokio::spawn(async move { j2.list(pos, 0, Duration::from_secs(10), true).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    jobs.run_batch(vec![spec("f", 1, &["sleep", "100"])], "s")
        .await;
    let got = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.jobs[0].state, "running");
    let mut pos = got.next_seq;
    let done = loop {
        let r = jobs.list(pos, 0, Duration::from_secs(5), false).await;
        pos = r.next_seq;
        if let Some(j) = r.jobs.iter().find(|j| j.state == "succeeded") {
            break j.clone();
        }
    };
    assert_eq!(done.job_id, "f");
    assert!(done.seq > got.jobs[0].seq);
    // Nothing new: a short wait answers empty with the heartbeat.
    let idle = jobs.list(pos, 0, Duration::from_millis(50), false).await;
    assert!(idle.jobs.is_empty());
    assert!(idle.node.unwrap().host_time_ms > 0);
}

/// A scheduler cursor ahead of the ledger (numbering that once went
/// backwards) is served from the start with the real position, so the
/// scheduler can move its cursor back.
#[tokio::test]
async fn a_cursor_ahead_of_the_ledger_is_reset() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    jobs.run_batch(vec![spec("g", 1, &["sleep", "100"])], "s")
        .await;
    let real = jobs.list(0, 0, Duration::ZERO, false).await;
    assert!(!real.jobs.is_empty());
    let stale = jobs
        .list(real.next_seq + 20, 0, Duration::ZERO, false)
        .await;
    assert!(!stale.jobs.is_empty(), "served from the start");
    assert_eq!(
        stale.next_seq, real.next_seq,
        "and says where the numbering is"
    );
}

/// The runner stops mid-job (the daemon was killed): opening it again ends
/// the job with `error`, removes its Space, keeps finished jobs and their
/// fences, and counts the restart in its epoch.
#[tokio::test]
async fn a_restart_mid_job_ends_it_with_error() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let (d, e) = (dir.path().to_path_buf(), exec.clone());
    // The "process" runs on its own runtime, off this async thread.
    let ledger_id = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let id = rt.block_on(async move {
            let jobs = NodeJobs::open(config(&d, 4), Arc::new(e)).unwrap();
            jobs.run_batch(vec![spec("done", 1, &["echo", "ok"])], "s")
                .await;
            wait_state(&jobs, "done", "succeeded").await;
            jobs.run_batch(vec![spec("mid", 1, &["hang"])], "s").await;
            jobs.cancel("fenced", 4, "x").await;
            jobs.status().ledger_id
        });
        // The process dies: every task stops.
        rt.shutdown_background();
        id
    })
    .join()
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(exec.clone())).unwrap();
    let st = jobs.status();
    assert_eq!((st.epoch, st.ledger_id.as_str()), (2, ledger_id.as_str()));
    let mid = wait_state(&jobs, "mid", "error").await;
    assert!(mid.error.contains("restarted"), "{}", mid.error);
    assert_eq!(
        exec.seen.lock().unwrap().removed,
        vec![cua_cluster::model::space_name("mid", 1)]
    );
    assert_eq!(jobs.get("done").unwrap().stdout, b"ok\n");
    let late = jobs
        .run_batch(vec![spec("fenced", 3, &["echo"])], "s")
        .await;
    assert_eq!(late[0].outcome, "stale");
    // Redelivering the crashed attempt reports its error instead of running
    // it again; a new attempt runs.
    let again = jobs.run_batch(vec![spec("mid", 1, &["echo"])], "s").await;
    assert_eq!(again[0].outcome, "duplicate");
    assert_eq!(
        jobs.run_batch(vec![spec("mid", 2, &["echo"])], "s").await[0].outcome,
        "accepted"
    );
    wait_state(&jobs, "mid", "succeeded").await;
    assert_eq!(st.jobs_running, 0);
}

/// A Space that cannot be removed after a restart holds up neither the other
/// interrupted jobs nor, after a while, the host.
#[tokio::test(start_paused = true)]
async fn a_stuck_removal_after_a_restart_does_not_hold_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let mut ledger = String::new();
    for (seq, id) in [(1, "stuck"), (2, "other")] {
        let running = cua_cluster::ledger::JobRecord {
            job_id: id.into(),
            attempt: 1,
            seq,
            space: format!("{id}-1"),
            accepted_at_ms: 1,
            ..Default::default()
        };
        ledger += &serde_json::to_string(&running).unwrap();
        ledger.push('\n');
    }
    std::fs::write(dir.path().join("ledger.jsonl"), ledger).unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    wait_state(&jobs, "other", "error").await;
    assert_eq!(jobs.get("stuck").unwrap().state().as_str(), "running");
    let early = jobs.run_batch(vec![spec("new", 1, &["echo"])], "s").await;
    assert_eq!(early[0].outcome, "rejected");
    tokio::time::sleep(Duration::from_secs(600)).await;
    wait_state(&jobs, "stuck", "error").await;
    let late = jobs.run_batch(vec![spec("new", 1, &["echo"])], "s").await;
    assert_eq!(late[0].outcome, "accepted", "{}", late[0].reason);
}

/// An executor that panics ends that job with `error` and gives back what
/// the job held.
#[tokio::test]
async fn a_panic_in_the_executor_ends_the_job_and_frees_its_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let jobs = NodeJobs::open(config(dir.path(), 1), Arc::new(exec.clone())).unwrap();
    jobs.run_batch(vec![spec("p", 1, &["panic"])], "s").await;
    wait_state(&jobs, "p", "error").await;
    assert_eq!(jobs.status().jobs_running, 0);
    assert_eq!(exec.seen.lock().unwrap().removed.len(), 1);
    let next = jobs.run_batch(vec![spec("n", 1, &["echo"])], "s").await;
    assert_eq!(next[0].outcome, "accepted", "{}", next[0].reason);
}

/// The disk failed while a job ended, then works again: the host takes jobs
/// again on its own. Nothing else writes the ledger of a host that refuses
/// every job.
#[cfg(unix)]
#[tokio::test]
async fn a_host_takes_jobs_again_once_its_disk_works() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger.jsonl");
    // A FIFO whose reader is gone: every write fails.
    let made = std::process::Command::new("mkfifo").arg(&ledger).status();
    assert!(made.unwrap().success());
    let reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&ledger)
        .unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    drop(reader);
    jobs.cancel("gone", 1, "x").await;
    let r = jobs.run_batch(vec![spec("a", 1, &["echo"])], "s").await;
    assert_eq!(r[0].outcome, "rejected");
    assert!(r[0].reason.contains("job ledger"), "{}", r[0].reason);
    std::fs::write(dir.path().join("fixed"), b"").unwrap();
    std::fs::rename(dir.path().join("fixed"), &ledger).unwrap();
    for _ in 0..1000 {
        if jobs.status().problem.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let r = jobs.run_batch(vec![spec("a", 1, &["echo"])], "s").await;
    assert_eq!(r[0].outcome, "accepted", "{}", r[0].reason);
}

/// Job failures keep their kind: a non-zero exit is `failed`, a Space that
/// does not start is `error`.
#[tokio::test]
async fn failures_keep_their_kind() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    jobs.run_batch(
        vec![spec("x", 1, &["exit", "3"]), spec("n", 1, &["nospace"])],
        "s",
    )
    .await;
    let x = wait_state(&jobs, "x", "failed").await;
    assert_eq!(x.exit_code, Some(3));
    let n = wait_state(&jobs, "n", "error").await;
    assert!(n.error.contains("did not start"));
}

/// A runtime installed while the host runs (an external runtime provider)
/// is advertised and admitted without reopening the runner.
#[tokio::test]
async fn a_runtime_installed_while_running_is_offered() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(exec.clone())).unwrap();
    let mut job = spec("ext", 1, &["echo", "hi"]);
    job.runtime = "acme".into();
    let refused = jobs.run_batch(vec![job.clone()], "s").await;
    assert_eq!(refused[0].outcome, "rejected");
    assert!(
        refused[0]
            .reason
            .contains("does not offer the acme runtime"),
        "{}",
        refused[0].reason
    );
    assert!(!jobs.status().runtimes.contains(&"acme".to_string()));

    exec.runtimes.lock().unwrap().push("acme".into());
    assert!(jobs.status().runtimes.contains(&"acme".to_string()));
    job.attempt = 2;
    assert_eq!(jobs.run_batch(vec![job], "s").await[0].outcome, "accepted");
    wait_state(&jobs, "ext", "succeeded").await;
}

/// Two accounts that share a host: each sees, cancels and fences only its
/// own jobs, even when they pick the same job ids.
#[tokio::test]
async fn accounts_on_one_host_never_see_or_touch_each_others_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(exec.clone())).unwrap();
    let a = jobs
        .run_batch_for("ada", vec![spec("p-1", 1, &["sleep", "300"])], "pool")
        .await;
    assert_eq!(a[0].outcome, "accepted");
    assert_eq!(a[0].job_id, "p-1", "ids come back as the caller sent them");
    // Bob uses the same id: a different job, not a duplicate or a fence.
    let b = jobs
        .run_batch_for("bob", vec![spec("p-1", 1, &["echo", "bob"])], "pool")
        .await;
    assert_eq!(b[0].outcome, "accepted");
    for _ in 0..500 {
        if jobs.get_for("bob", "p-1", true).unwrap().state == "succeeded" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(jobs.get_for("bob", "p-1", true).unwrap().stdout, b"bob\n");
    // Bob cannot cancel (or fence with a higher attempt) Ada's job.
    jobs.cancel_for("bob", "p-1", 9, "mine").await;
    assert_eq!(
        jobs.get_for("ada", "p-1", false).unwrap().state,
        "running",
        "Ada's job runs on"
    );
    // Each one's feed lists only its own jobs.
    let feed = jobs
        .list_for("bob", 0, 100, Duration::from_secs(2), true)
        .await;
    assert!(feed.jobs.iter().all(|j| j.job_id == "p-1"));

    let all = jobs.list(0, 100, Duration::ZERO, false).await;
    assert!(all.jobs.iter().any(|j| j.job_id == "ada/p-1"));
    assert!(all.jobs.iter().any(|j| j.job_id == "bob/p-1"));
    let ada_feed = jobs.list_for("ada", 0, 100, Duration::ZERO, false).await;
    assert_eq!(ada_feed.jobs.len(), 1);
    assert!(jobs.get_for("carol", "p-1", false).is_none());
    jobs.cancel_for("ada", "p-1", 1, "done").await;
    for _ in 0..500 {
        if jobs.get_for("ada", "p-1", false).unwrap().state == "canceled" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("Ada could not cancel her own job");
}

/// Reclaiming comes before refusing: capacity held by what nobody uses
/// (idle warm members, expired Spaces) is freed, then the job is judged.
#[tokio::test]
async fn idle_capacity_is_reclaimed_before_a_job_is_refused() {
    use cua_cluster::node::External;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 2), Arc::new(FakeExec::new())).unwrap();
    // Two CPUs held outside the runner, by Spaces nobody uses.
    let held = Arc::new(AtomicU32::new(2000));
    let h = held.clone();
    jobs.set_external(move || External {
        millicpus: h.load(SeqCst),
        memory_mb: 0,
        running: Default::default(),
    });
    // Nothing can be reclaimed yet: refused for CPU, as before.
    let acks = jobs.run_batch(vec![spec("a", 1, &["echo"])], "s").await;
    assert_eq!(acks[0].outcome, "rejected");
    assert!(acks[0].reason.contains("CPU"), "{}", acks[0].reason);

    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (h, a) = (held.clone(), asked.clone());
    jobs.set_reclaim(move |millicpus, memory_mb| {
        let (h, a) = (h.clone(), a.clone());
        async move {
            a.lock().unwrap().push((millicpus, memory_mb));
            h.store(0, SeqCst);
        }
    });
    let acks = jobs.run_batch(vec![spec("b", 1, &["echo"])], "s").await;
    assert_eq!(acks[0].outcome, "accepted", "{}", acks[0].reason);
    assert_eq!(*asked.lock().unwrap(), [(1000, 0)], "short by one CPU");

    // Room to spare: nothing is reclaimed.
    held.store(0, SeqCst);
    asked.lock().unwrap().clear();
    let acks = jobs.run_batch(vec![spec("c", 1, &["echo"])], "s").await;
    assert_eq!(acks[0].outcome, "accepted");
    assert!(asked.lock().unwrap().is_empty());

    // A reclaim that frees nothing leaves the refusal in place.
    held.store(2000, SeqCst);
    jobs.set_reclaim(|_, _| async {});
    let acks = jobs.run_batch(vec![spec("d", 1, &["hang"])], "s").await;
    assert_eq!(acks[0].outcome, "rejected");
}

/// An executor that keeps `vm` from jobs only (as a Linux host does): the
/// host's status lists what it creates as Spaces (so Spaces and forks place
/// there), while a job that asks for `vm` is refused up front.
struct VmNotForJobs(FakeExec);

#[async_trait::async_trait]
impl cua_cluster::node::JobExecutor for VmNotForJobs {
    async fn run(
        &self,
        job: &cua_cluster::JobSpec,
        space: &str,
        cancel: tokio_util::sync::CancellationToken,
    ) -> cua_cluster::node::ExecOutcome {
        self.0.run(job, space, cancel).await
    }
    async fn remove_space(&self, space: &str) {
        self.0.remove_space(space).await
    }
    fn offers(&self) -> cua_cluster::node::Offers {
        let mut o = self.0.offers();
        o.kinds.retain(|k| k != "vm");
        o
    }
    fn space_offers(&self) -> cua_cluster::node::Offers {
        self.0.offers()
    }
}

#[tokio::test]
async fn status_lists_the_kinds_it_creates_as_spaces_and_jobs_refuse_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(
        config(dir.path(), 2),
        Arc::new(VmNotForJobs(FakeExec::new())),
    )
    .unwrap();
    assert_eq!(jobs.status().kinds, ["container", "vm"]);
    let mut vm = spec("v", 1, &["echo"]);
    vm.kind = "vm".into();
    let r = jobs.run_batch(vec![vm], "s").await;
    assert!(
        r[0].reason.contains("does not create vm Spaces"),
        "{}",
        r[0].reason
    );
}

/// A member of a gang of scheduler `pool` that runs until it is canceled.
fn member(id: &str) -> cua_proto::env::v1::HostJobSpec {
    let mut s = spec(id, 1, &["hang"]);
    s.env.insert("CUA_RANK".into(), "0".into());
    s.env.insert("CUA_PEERS".into(), "127.0.0.1:1".into());
    s
}

/// One feed call of a scheduler at `term` (`None`: it names none).
async fn feed(jobs: &NodeJobs, term: Option<u64>) {
    feed_refs(
        jobs,
        term.map(|t| lease_ref("pool", t)).into_iter().collect(),
    )
    .await;
}

async fn feed_refs(jobs: &NodeJobs, release: Vec<HostJobRef>) {
    let req = ListHostJobsRequest {
        without_output: true,
        release,
        ..Default::default()
    };
    jobs.feed(None, &req).await;
}

async fn feed_for(jobs: &NodeJobs, term: Option<u64>, ms: u64) {
    let end = std::time::Instant::now() + Duration::from_millis(ms);
    while std::time::Instant::now() < end {
        feed(jobs, term).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Only the newest term keeps a gang member alive: neither a coordinator
/// whose term is over nor a feed call without one puts off the self-fence.
#[tokio::test]
async fn a_superseded_term_does_not_put_off_the_self_fence() {
    for stale in [Some(1), None] {
        let dir = tempfile::tempdir().unwrap();
        let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
        jobs.set_self_fence_after(Duration::from_millis(1500));
        feed(&jobs, Some(1)).await;
        jobs.run_batch(vec![member("pool-1")], "pool").await;
        // Term 2 took over: it keeps the member alive past the fence time.
        feed_for(&jobs, Some(2), 3000).await;
        assert_eq!(jobs.get("pool-1").unwrap().state().as_str(), "running");
        // Only the old coordinator still calls.
        feed_for(&jobs, stale, 3000).await;
        let r = wait_state(&jobs, "pool-1", "canceled").await;
        assert!(r.error.starts_with(FENCED), "{stale:?}: {}", r.error);
        // Nor does its term come back once the newer one lapsed.
        jobs.run_batch(vec![member("pool-2")], "pool").await;
        feed(&jobs, Some(2)).await;
        feed_for(&jobs, Some(1), 3000).await;
        wait_state(&jobs, "pool-2", "canceled").await;
    }
}

/// Schedulers from before terms keep their members with feed calls, also
/// where one that named a term ran before them.
#[tokio::test]
async fn a_scheduler_without_terms_keeps_its_members_with_feed_calls() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    jobs.set_self_fence_after(Duration::from_secs(1));
    jobs.run_batch(vec![member("pool-1")], "pool").await;
    feed_for(&jobs, None, 2500).await;
    assert_eq!(jobs.get("pool-1").unwrap().state().as_str(), "running");
    feed(&jobs, Some(7)).await;
    feed_for(&jobs, None, 2500).await;
    wait_state(&jobs, "pool-1", "canceled").await;
    jobs.run_batch(vec![member("pool-2")], "pool").await;
    feed_for(&jobs, None, 2500).await;
    assert_eq!(jobs.get("pool-2").unwrap().state().as_str(), "running");
}

/// On a shared host a term counts only for the account that sent it.
#[tokio::test]
async fn a_term_is_its_accounts_own() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    jobs.set_self_fence_after(Duration::from_secs(1));
    jobs.release(Some("ada"), &[lease_ref("pool", 1)]);
    jobs.run_batch_for("ada", vec![member("pool-1")], "pool")
        .await;
    for _ in 0..50 {
        jobs.release(Some("bob"), &[lease_ref("pool", 9)]);
        jobs.release(Some("ada"), &[lease_ref("pool", 1)]);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let state = || jobs.get_for("ada", "pool-1", false).unwrap().state;
    assert_eq!(state(), "running");
    for _ in 0..50 {
        jobs.release(Some("bob"), &[lease_ref("pool", 9)]);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(state(), "canceled");
}

/// A cancel sent again does not change why the job stopped.
#[tokio::test]
async fn a_job_ends_with_the_reason_of_its_first_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    jobs.run_batch(vec![member("pool-1")], "pool").await;
    jobs.cancel("pool-1", 1, "first").await;
    jobs.cancel("pool-1", 1, "again").await;
    assert_eq!(wait_state(&jobs, "pool-1", "canceled").await.error, "first");
}

/// A job attempt whose id looks like a lease is none: it neither sets a term
/// nor renews one.
#[tokio::test]
async fn a_job_attempt_named_like_a_lease_is_no_lease() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    jobs.set_self_fence_after(Duration::from_secs(1));
    let named = |term| HostJobRef {
        attempt: 1,
        ..lease_ref("pool", term)
    };
    feed(&jobs, Some(1)).await;
    jobs.run_batch(vec![member("pool-1")], "pool").await;
    // Taken for a lease, term 9 would end term 1.
    feed_refs(&jobs, vec![named(9)]).await;
    feed_for(&jobs, Some(1), 2500).await;
    assert_eq!(jobs.get("pool-1").unwrap().state().as_str(), "running");
    for _ in 0..50 {
        feed_refs(&jobs, vec![named(1)]).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    wait_state(&jobs, "pool-1", "canceled").await;
}

/// A coordinator whose term is over is no sign of life either for members
/// that live by feed calls (started after the lease lapsed).
#[tokio::test]
async fn a_superseded_term_is_no_sign_of_life() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    jobs.set_self_fence_after(Duration::from_secs(1));
    feed(&jobs, Some(2)).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    jobs.run_batch(vec![member("pool-1")], "pool").await;
    feed_for(&jobs, None, 2500).await;
    assert_eq!(jobs.get("pool-1").unwrap().state().as_str(), "running");
    feed_for(&jobs, Some(1), 3000).await;
    let r = jobs.get("pool-1").unwrap();
    assert_eq!(r.state().as_str(), "canceled");
    assert!(r.error.starts_with(FENCED), "{}", r.error);
}

/// The lease of one pool is no sign of life for a member of another pool of
/// the same account that lives by feed calls: that pool may be gone.
#[tokio::test]
async fn a_lease_keeps_only_its_own_pools_members() {
    for owner in [None, Some("ada")] {
        let dir = tempfile::tempdir().unwrap();
        let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
        jobs.set_self_fence_after(Duration::from_secs(1));
        let feed = async |refs: Vec<HostJobRef>, times: u32| {
            for _ in 0..times {
                let req = ListHostJobsRequest {
                    without_output: true,
                    release: refs.clone(),
                    ..Default::default()
                };
                jobs.feed(owner, &req).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let id = |id: &str| owner.map_or(id.to_string(), |o| format!("{o}/{id}"));
        let state = |j: &str| jobs.get(&id(j)).unwrap().state().as_str().to_string();
        let mut members = vec![member("dead-1"), member("pool-1")];
        for m in &mut members {
            m.job_id = id(&m.job_id);
        }
        jobs.run_batch(members, "pool").await;
        // Both live by feed calls without a term.
        feed(vec![], 50).await;
        assert_eq!(state("dead-1"), "running", "{owner:?}");
        // Only the other pool still calls, with its lease.
        feed(vec![lease_ref("pool", 1)], 60).await;
        assert_eq!(state("pool-1"), "running", "{owner:?}");
        let r = jobs.get(&id("dead-1")).unwrap();
        assert_eq!(r.state().as_str(), "canceled", "{owner:?}");
        assert!(r.error.starts_with(FENCED), "{owner:?}: {}", r.error);
    }
}

/// A host that keeps records for a short time only still remembers the lease
/// a running member lives by.
#[tokio::test]
async fn a_lease_is_kept_while_a_member_lives_by_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path(), 4);
    cfg.retention = Duration::from_millis(1);
    let jobs = NodeJobs::open(cfg, Arc::new(FakeExec::new())).unwrap();
    jobs.set_self_fence_after(Duration::from_secs(3));
    feed(&jobs, Some(1)).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    jobs.run_batch(vec![member("pool-1")], "pool").await;
    // Its lease lapses before it is due, and calls without a term go on.
    let end = std::time::Instant::now() + Duration::from_secs(6);
    while std::time::Instant::now() < end
        && jobs
            .get("pool-1")
            .is_some_and(|r| r.state().as_str() == "running")
    {
        feed(&jobs, None).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        std::time::Instant::now() < end,
        "a feed call without a term kept it running"
    );
}

/// The jobs of the accounts a host is shared with fit in what its owner
/// leaves them, together; a job's end gives its part back, and the owner's
/// own jobs neither count nor are limited.
#[tokio::test]
async fn jobs_of_other_accounts_stay_within_the_owners_limits_together() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 16), Arc::new(FakeExec::new())).unwrap();
    let hang = |id: &str| vec![spec(id, 1, &["hang"])];
    let two = SharedRoom {
        jobs: Some(2),
        ..Default::default()
    };
    for (who, id) in [("bob", "p-1"), ("carol", "p-1")] {
        let a = jobs.run_batch_shared(who, hang(id), "s", &two).await;
        assert_eq!(a[0].outcome, "accepted", "{a:?}");
        assert_eq!(a[0].job_id, id);
    }
    let used = SharedUse {
        jobs: 2,
        memory_mb: 512,
        macos_vms: 0,
    };
    assert_eq!(jobs.shared_use(), used);
    let a = jobs.run_batch_shared("bob", hang("p-2"), "s", &two).await;
    assert_eq!(a[0].outcome, "rejected");
    assert!(a[0].reason.contains("limits the Spaces"), "{}", a[0].reason);
    let memory = SharedRoom {
        memory_mb: Some(700),
        ..Default::default()
    };
    let a = jobs
        .run_batch_shared("bob", hang("p-2"), "s", &memory)
        .await;
    assert!(a[0].reason.contains("limits the memory"), "{}", a[0].reason);
    // A size that would wrap around does not fit either.
    let mut huge = hang("p-3");
    huge[0].memory_mb = u64::MAX;
    let a = jobs
        .run_batch_shared("bob", huge, "s", &SharedRoom::default())
        .await;
    assert_eq!(a[0].outcome, "rejected", "{a:?}");
    // The owner's.
    let a = jobs.run_batch_for("ada", hang("p-1"), "s").await;
    assert_eq!(a[0].outcome, "accepted");
    assert_eq!(jobs.shared_use(), used);
    // Bob cancels his: Carol's and the owner's run on, and there is room.
    jobs.cancel_shared("bob", "p-1", 0, "").await.unwrap();
    for _ in 0..500 {
        if jobs.shared_use().jobs == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(jobs.shared_use().jobs, 1);
    for who in ["carol", "ada"] {
        assert_eq!(jobs.get_for(who, "p-1", false).unwrap().state, "running");
    }
    let a = jobs.run_batch_shared("bob", hang("p-2"), "s", &two).await;
    assert_eq!(a[0].outcome, "accepted", "{a:?}");
}

/// The runner refuses what is the owner's whatever its caller checked.
#[tokio::test]
async fn the_runner_refuses_the_owners_space_and_services_to_other_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let mut exec = FakeExec::new();
    exec.kinds.push("machine".into());
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(exec.clone())).unwrap();
    let mut machine = spec("p-1", 1, &["echo"]);
    machine.kind = "machine".into();
    let mut service = spec("p-2", 1, &["echo"]);
    service.services = vec!["compat:x".into()];
    let mut gang = spec("p-3", 1, &["echo"]);
    gang.env = [("CUA_RANK", "0"), ("CUA_PEERS", "a:1,b:1")]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
    let acks = jobs
        .run_batch_shared(
            "bob",
            vec![machine, service, gang, spec("p-4", 1, &["echo"])],
            "s",
            &SharedRoom::default(),
        )
        .await;
    let outcomes: Vec<&str> = acks.iter().map(|a| a.outcome.as_str()).collect();
    assert_eq!(
        outcomes,
        ["rejected", "rejected", "rejected", "accepted"],
        "{acks:?}"
    );
    for id in ["p-1", "p-2", "p-3"] {
        assert_eq!(exec.starts(&format!("bob/{id}")), 0);
        assert!(jobs.get_for("bob", id, false).is_none());
    }
}

/// A cancel's reason is kept, so it is bounded.
#[tokio::test]
async fn a_long_cancel_reason_is_cut() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(FakeExec::new())).unwrap();
    let why = "x".repeat(1 << 20);
    let job = jobs.cancel_shared("bob", "p-1", 1, &why).await.unwrap();
    assert_eq!(job.error.len(), 1000);
}

/// A caller that hangs up while its batch is being recorded (an RPC whose
/// client went away) does not leave the job recorded as running, its
/// capacity taken, and never started.
#[tokio::test]
async fn a_batch_whose_caller_hangs_up_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let jobs = NodeJobs::open(config(dir.path(), 1), Arc::new(exec.clone())).unwrap();
    {
        let mut call = Box::pin(jobs.run_batch(vec![spec("j1", 1, &["echo", "hi"])], "s"));
        // Polled once: the batch is on its way to the ledger.
        std::future::poll_fn(|cx| {
            assert!(call.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }
    wait_state(&jobs, "j1", "succeeded").await;
    assert_eq!(exec.starts("j1"), 1);
    // Its capacity is free again (the host has one CPU).
    let next = jobs
        .run_batch(vec![spec("j2", 1, &["echo", "hi"])], "s")
        .await;
    assert_eq!(next[0].outcome, "accepted", "{next:?}");
}

/// Large outputs come over several answers, each one a client can receive: an
/// answer over the message limit would fail at the same cursor forever.
#[tokio::test]
async fn the_feed_never_answers_more_than_a_client_takes() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = NodeJobs::open(config(dir.path(), 16), Arc::new(FakeExec::new())).unwrap();
    let text = "x".repeat(10 << 20);
    for i in 0..8 {
        let mut s = spec(&format!("j{i}"), 1, &["echo", &text]);
        s.max_output_bytes = 16 << 20;
        let a = jobs.run_batch(vec![s], "s").await;
        assert_eq!(a[0].outcome, "accepted", "{}", a[0].reason);
    }
    for i in 0..8 {
        wait_state(&jobs, &format!("j{i}"), "succeeded").await;
    }
    let mut got = std::collections::BTreeSet::new();
    let mut at = 0;
    for _ in 0..100 {
        let r = jobs.list(at, 1000, Duration::from_millis(500), true).await;
        let bytes: usize = r.jobs.iter().map(|j| j.stdout.len()).sum();
        assert!(
            bytes < cua_spacesd_client::MAX_MESSAGE_BYTES,
            "{bytes} bytes in one answer"
        );
        assert!(!r.more || r.next_seq > at, "no progress");
        at = r.next_seq;
        got.extend(
            r.jobs
                .iter()
                .filter(|j| j.state == "succeeded" && j.stdout.len() == text.len() + 1)
                .map(|j| j.job_id.clone()),
        );
        if got.len() == 8 {
            return;
        }
    }
    panic!("only {got:?}");
}

/// A newer attempt supersedes a running one, the old one stops, and only then
/// does the ledger write of the newer one fail. The old attempt recorded no
/// end (it was superseded), so taking the newer one back must end it: nothing
/// else ever would, and the host would report it running for good.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_acceptance_leaves_no_job_running_that_already_ended() {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger.jsonl");
    // A FIFO: its writes work while it is read, wait while it is full, and
    // fail once its reader is gone.
    let made = std::process::Command::new("mkfifo").arg(&ledger).status();
    assert!(made.unwrap().success());
    let mut reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&ledger)
        .unwrap();
    let exec = FakeExec::new();
    let jobs = NodeJobs::open(config(dir.path(), 4), Arc::new(exec.clone())).unwrap();
    let a = jobs.run_batch(vec![spec("j", 1, &["hang"])], "s").await;
    assert_eq!(a[0].outcome, "accepted", "{}", a[0].reason);
    while exec.starts("j") == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut fill = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&ledger)
        .unwrap();
    while fill.write(&[b' '; 512]).is_ok() {}
    while fill.write(b" ").is_ok() {}

    let newer = tokio::spawn({
        let jobs = jobs.clone();
        async move { jobs.run_batch(vec![spec("j", 2, &["hang"])], "s").await }
    });
    // The write of attempt 2 waits; attempt 1 stops meanwhile.
    while !exec.seen.lock().unwrap().live.is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!newer.is_finished(), "the ledger write should be waiting");
    let _ = reader.read(&mut [0; 0]);
    drop(reader);
    let acks = newer.await.unwrap();
    assert_eq!(acks[0].outcome, "rejected");

    let end = wait_state(&jobs, "j", "canceled").await;
    assert_eq!(end.attempt, 1);
    assert!(end.finished_at_ms > 0);
    assert_eq!(jobs.status().jobs_running, 0);
}

/// The newest record passing its retention does not make a scheduler's
/// cursor look ahead of the ledger: nothing is served to it again.
#[tokio::test(start_paused = true)]
async fn a_cursor_stands_when_the_newest_record_expires() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path(), 4);
    cfg.retention = Duration::from_millis(1);
    let jobs = NodeJobs::open(cfg, Arc::new(FakeExec::new())).unwrap();
    jobs.run_batch(vec![spec("long", 1, &["hang"])], "s").await;
    jobs.run_batch(vec![spec("short", 1, &["echo", "x"])], "s")
        .await;
    let mut cursor = 0;
    for _ in 0..5000 {
        let feed = jobs.list(0, 0, Duration::ZERO, false).await;
        if feed.jobs.iter().any(|j| j.state == "succeeded") {
            cursor = feed.next_seq;
            break;
        }
        // The ledger is written by a real thread, on real time.
        std::thread::sleep(Duration::from_millis(1));
        tokio::task::yield_now().await;
    }
    assert!(cursor > 0, "the short job's end is in the feed");
    std::thread::sleep(Duration::from_millis(5));
    // Past the runner's next sweep.
    tokio::time::sleep(Duration::from_secs(61)).await;
    assert!(jobs.get("short").is_none(), "the ended job is forgotten");
    assert!(jobs.get("long").is_some());
    let next = jobs.list(cursor, 0, Duration::ZERO, false).await;
    assert_eq!((next.jobs.len(), next.next_seq), (0, cursor));
}
