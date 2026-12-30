//! What a VM job holds of the host while a VM runtime reports its capacity.
//! A test binary of its own: the report is set once per process.

mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{FakeExec, spec};
use cua_cluster::JobSpec;
use cua_cluster::node::{ExecOutcome, JobExecutor, NodeConfig, NodeJobs, Offers};
use cua_cluster::sysinfo::{VmCapacity, set_vm_capacity_report};
use tokio_util::sync::CancellationToken;

/// A host that runs jobs that name no kind as VMs (as it does a macOS image).
struct PicksVm(FakeExec);

#[async_trait]
impl JobExecutor for PicksVm {
    async fn run(&self, job: &JobSpec, space: &str, cancel: CancellationToken) -> ExecOutcome {
        self.0.run(job, space, cancel).await
    }

    async fn remove_space(&self, space: &str) {
        self.0.remove_space(space).await;
    }

    fn offers(&self) -> Offers {
        self.0.offers()
    }

    fn kind_of(&self, spec: &JobSpec) -> String {
        if spec.kind.is_empty() {
            "vm".into()
        } else {
            spec.kind.clone()
        }
    }
}

/// A job whose kind the host picks holds what a VM holds, and gives back
/// exactly that when it ends: the host takes as much work after as before.
#[tokio::test]
async fn a_job_the_host_runs_as_a_vm_gives_back_what_it_held() {
    set_vm_capacity_report(8.0, || {
        Some(VmCapacity {
            memory_free_mb: 32 * 1024,
            typical_mb: 256,
            vcpu_overcommit: 8.0,
        })
    });
    let dir = tempfile::tempdir().unwrap();
    let config = NodeConfig {
        dir: dir.path().to_path_buf(),
        millicpus_total: 4000,
        memory_total_mb: 512,
        jobs_max: 0,
        min_available_mb: 0,
        retention: Duration::from_secs(3600),
        output_retention: Duration::from_secs(3600),
        boot_id: "boot".into(),
    };
    let jobs = NodeJobs::open(config, Arc::new(PicksVm(FakeExec::new()))).unwrap();
    let free = |jobs: &NodeJobs| {
        let s = jobs.status();
        (s.millicpus_free, s.memory_free_mb)
    };
    assert_eq!(free(&jobs), (4000, 512));

    let acks = jobs.run_batch(vec![spec("j", 1, &["hang"])], "s").await;
    assert_eq!(acks[0].outcome, "accepted", "{}", acks[0].reason);
    let during = free(&jobs);

    jobs.cancel("j", 1, "").await;
    for _ in 0..500 {
        if jobs.status().jobs_running == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(jobs.status().jobs_running, 0);
    // An eighth of its CPU while it ran; its memory is measured, not reserved.
    assert_eq!((during, free(&jobs)), ((3875, 512), (4000, 512)));
}
